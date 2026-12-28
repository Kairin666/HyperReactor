#![cfg(feature = "sqlite")]
//! Host-level checks for the opt-in, Host-owned dynamic SQL registry core.
//!
//! Phase 1 only reads a source Trigger's archived commit window through the
//! explicit `Host::sql_*` API. There is no model/configuration registration
//! path, no SQL-block rendering and no registry signal delivery yet: those
//! contracts are deliberately still unimplemented and fail closed.

use hyperreactor_kernel::{
    Handle, Rights, Ring,
    contract::{
        TriggerConfig,
        config::{BlockKind, BlockSpec, ExternalSpec, Protocol, RenewMode, SourceKind, TargetKind},
    },
    history::{Consumer, Owner, Reject, SqlId, SqlRead, SqlState, TriggerRef},
    host::{
        Host, HostDeps, ManualClock,
        config::{HostConfig, SqlProgramConfig},
        testing::RecordingDevice,
    },
    prompt::Feed,
    security::{Mode, Policy, Rule},
    transport::{
        TransportEvent,
        testing::{ScriptedTransport, Step},
    },
    triggers::Event,
};
use std::sync::Arc;
use std::time::Duration;

const NOW: u64 = 1_000_000;

fn open_policy() -> Policy {
    let mut policy = Policy::default();
    for rule in [
        Rule::TargetIdentity,
        Rule::HitTestMissing,
        Rule::HitTestFailed,
        Rule::UnidentifiedTarget,
    ] {
        policy.set(rule, Mode::Off);
    }
    policy
}

fn model_trigger(channel: &str, blocks: Vec<BlockSpec>) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec {
        channel: channel.to_owned(),
    });
    config.target.kind = TargetKind::Llm;
    config.inference.protocol = Protocol::Functions;
    config.input.blocks = blocks;
    config.limits.max_fires = Some(100);
    config.limits.expires_at_us = Some(1_000_000_000);
    config.lifecycle.renew_mode = RenewMode::Auto;
    config
}

fn text_trigger(channel: &str) -> TriggerConfig {
    model_trigger(
        channel,
        vec![BlockSpec {
            kind: BlockKind::Text,
            text: "look".to_owned(),
            ..Default::default()
        }],
    )
}

/// A model Trigger whose single `sql` block gives it one real text Feed. Its
/// static program is never fired; the Feed is only the authorized channel for
/// `Host::sql_read` in these tests.
fn sql_reader_trigger(channel: &str) -> TriggerConfig {
    model_trigger(
        channel,
        vec![BlockSpec {
            kind: BlockKind::Sql,
            source: Some("sql:probe".to_owned()),
            ..Default::default()
        }],
    )
}

fn successful_script(text: &str) -> Vec<Step> {
    vec![
        Step::Event(TransportEvent::TextDelta(text.to_owned())),
        Step::Event(TransportEvent::Completed { usage: None }),
    ]
}

struct World {
    host: Host,
    now: u64,
}

impl World {
    fn new(transport: ScriptedTransport) -> Self {
        let mut config = HostConfig::default();
        config.tools.enabled = false;
        config.concurrency.slots = 16;
        config.security.policy = open_policy();
        // A static program keeps the existing `sql:probe` block shape valid
        // without using it as the source of the registry's window.
        config.sql_programs.programs.insert(
            "probe".to_owned(),
            SqlProgramConfig {
                query: "SELECT 1 AS v".to_owned(),
                bindings: Vec::new(),
                nodes: None,
            },
        );
        let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
        deps.clock = Arc::new(ManualClock::new(NOW));
        deps.model = Some(Arc::new(transport));
        Self {
            host: Host::new(config, deps),
            now: NOW,
        }
    }

    fn step(&mut self, advance_us: u64) {
        self.now = self.now.saturating_add(advance_us);
        self.host.step(self.now);
    }

    /// Same bounded settle loop as the existing Host integration harnesses:
    /// wait for no live rounds and a writable/ready archive, then take one
    /// extra pass so a scheduling-point SQL run can observe the commit.
    fn settle(&mut self) {
        for _ in 0..40_000 {
            self.step(1_000);
            let rounds_idle = self.host.rounds().is_empty() && self.host.llm_rounds().is_empty();
            let archive_ready =
                !self.host.archive().is_wired() || self.host.archive().writes_ready();
            if rounds_idle && archive_ready {
                self.step(1_000);
                if self.host.rounds().is_empty() && self.host.llm_rounds().is_empty() {
                    return;
                }
            }
            std::thread::sleep(Duration::from_micros(100));
        }
        panic!("world did not settle");
    }

    fn register(&mut self, slot: usize, config: TriggerConfig) -> Handle {
        self.host
            .register(slot, Ring::Reactor, Rights::ALL, Arc::new(config), self.now)
            .expect("register trigger")
    }

    fn deliver(&mut self, channel: &str) {
        self.host.deliver(
            Event::ExternalChannel {
                channel: channel.to_owned(),
            },
            self.now,
        );
    }
}

fn first_feed(host: &Host, handle: Handle) -> Feed {
    host.kernel()
        .feeds(handle)
        .expect("registered model trigger has a recipe")
        .next()
        .expect("reader trigger has a feed")
}

fn read_ready_text(host: &Host, id: SqlId, consumer: Handle, feed: Feed) -> String {
    match host.sql_read(id, consumer, feed) {
        SqlRead::Ready { text, .. } => text,
        other => panic!("expected Ready, got {other:?}"),
    }
}

#[test]
fn host_sql_registration_is_host_owned_restricted_and_rejects_signals() {
    let mut world = World::new(ScriptedTransport::new(Vec::new()));
    let source = world.register(0, text_trigger("source"));
    let reader = world.register(1, sql_reader_trigger("reader"));
    let feed = first_feed(&world.host, reader);
    let source_ref = TriggerRef::following(source);
    let reader_ref = TriggerRef::following(reader);

    // Before the explicit opt-in every registry operation is a no-op/Unknown:
    // no registry exists merely because a Host was constructed.
    assert_eq!(world.host.sql_status(SqlId(1)), None);
    assert!(!world.host.sql_revoke(SqlId(1)));
    assert_eq!(
        world.host.sql_rebind(SqlId(1), source_ref),
        Err(Reject::Unknown)
    );
    assert_eq!(
        world.host.sql_read(SqlId(1), reader, feed),
        SqlRead::Unknown
    );

    // Phase 1 has no signal caller/named-signal contract. Refuse before the
    // registry is created or any id is consumed, for both signal-only and
    // signal+text consumers.
    for consumers in [
        vec![Consumer::signal(reader_ref)],
        vec![Consumer::both(reader_ref, feed.id)],
    ] {
        assert_eq!(
            world
                .host
                .sql_register(source_ref, "SELECT count(*) FROM items", 4, 0, &consumers),
            Err(Reject::Invalid)
        );
        assert_eq!(world.host.sql_status(SqlId(1)), None);
    }

    // The shared limited_select surface rejects writes/ATTACH/system tables
    // and non-whitelisted functions before anything is recorded.
    for query in [
        "DELETE FROM items",
        "UPDATE items SET body='x'",
        "INSERT INTO items VALUES(1,0,'x')",
        "ATTACH ':memory:' AS other",
        "SELECT * FROM sqlite_master",
        "SELECT randomblob(42)",
    ] {
        let consumers = [Consumer::text(reader_ref, feed.id)];
        assert!(
            matches!(
                world.host.sql_register(source_ref, query, 4, 0, &consumers),
                Err(Reject::Query(_))
            ),
            "{query}"
        );
        assert_eq!(world.host.sql_status(SqlId(1)), None, "{query}");
    }

    let consumers = [Consumer::text(reader_ref, feed.id)];
    assert_eq!(
        world.host.sql_register(
            source_ref,
            "SELECT count(*) FROM checkpoints",
            0,
            0,
            &consumers
        ),
        Err(Reject::Limit)
    );
    assert_eq!(world.host.sql_status(SqlId(1)), None);

    // The first valid registration takes id 1. Ownership is Host by API
    // construction; non-Host owners cannot be expressed by this surface.
    let id = world
        .host
        .sql_register(
            source_ref,
            "SELECT count(*) FROM checkpoints",
            4,
            0,
            &consumers,
        )
        .expect("valid Host-owned registration");
    assert_eq!(id, SqlId(1));
    let status = world.host.sql_status(id).expect("status");
    assert_eq!(status.owner, Owner::Host);
    assert_eq!(status.source, source_ref);
    assert_eq!(status.state, SqlState::Active);
    assert_eq!(status.revision, 0);
    assert_eq!(status.runs, 0);
    assert_eq!(status.pending, 0);
    assert_eq!(read_ready_text(&world.host, id, reader, feed), "[[0]]");

    // A read is valid only for the registered consumer handle + text feed;
    // neither the source Trigger nor another feed id is authorized.
    assert_eq!(
        world.host.sql_read(
            id,
            reader,
            Feed {
                id: feed.id + 1,
                ..feed
            }
        ),
        SqlRead::Denied
    );
    assert_eq!(world.host.sql_read(id, source, feed), SqlRead::Denied);

    // A refused registration never consumes an id; revoke drops the record.
    assert!(world.host.sql_revoke(id));
    assert!(!world.host.sql_revoke(id));
    assert_eq!(world.host.sql_status(id), None);
    assert_eq!(world.host.sql_read(id, reader, feed), SqlRead::Unknown);
    let id2 = world
        .host
        .sql_register(
            source_ref,
            "SELECT count(*) FROM checkpoints",
            4,
            0,
            &consumers,
        )
        .expect("registration after revoke");
    assert_eq!(id2, SqlId(2), "ids are never reused");
}

#[test]
fn host_sql_observes_only_successful_commits_and_runs_at_a_scheduling_point() {
    let transport = ScriptedTransport::new(vec![
        vec![Step::Event(TransportEvent::Failed {
            error: "test: round did not commit".to_owned(),
        })],
        successful_script("alpha"),
    ]);
    let mut world = World::new(transport);
    let failed_source = world.register(0, text_trigger("failed"));
    let reader = world.register(1, sql_reader_trigger("reader"));
    let ok_source = world.register(2, text_trigger("ok"));
    let feed = first_feed(&world.host, reader);
    let id = world
        .host
        .sql_register(
            TriggerRef::following(ok_source),
            "SELECT count(*) FROM checkpoints",
            8,
            0,
            &[Consumer::text(TriggerRef::following(reader), feed.id)],
        )
        .expect("valid registration");
    assert_eq!(read_ready_text(&world.host, id, reader, feed), "[[0]]");

    world.deliver("failed");
    world.settle();
    let after_failed = world
        .host
        .sql_status(id)
        .expect("status after failed round");
    assert_eq!(
        (
            after_failed.pending,
            after_failed.runs,
            after_failed.revision
        ),
        (0, 0, 0),
        "an aborted model round is not observed and runs no query"
    );
    assert_eq!(read_ready_text(&world.host, id, reader, feed), "[[0]]");

    world.deliver("ok");
    world.settle();
    let status = world.host.sql_status(id).expect("status after commit");
    assert_eq!(status.revision, 1);
    assert_eq!(status.pending, 0);
    assert!(
        status.runs >= 1,
        "the scheduling point must evaluate the dirty window"
    );
    assert_eq!(status.version.expect("version").revision, 1);
    let ready = read_ready_text(&world.host, id, reader, feed);
    assert_eq!(
        ready, "[[1]]",
        "failed trigger {failed_source:?} contributed no commit"
    );
    // The last run is stamped with a host scheduling instant, never a commit
    // callback or an external query.
    assert!(status.last_run_us.is_some());
}

#[test]
fn host_sql_min_version_never_serves_an_old_result() {
    let mut world = World::new(ScriptedTransport::repeating(successful_script("alpha")));
    let source = world.register(0, text_trigger("source"));
    let reader = world.register(1, sql_reader_trigger("reader"));
    let feed = first_feed(&world.host, reader);
    let id = world
        .host
        .sql_register(
            TriggerRef::following(source),
            "SELECT count(*) FROM checkpoints",
            8,
            2,
            &[Consumer::text(TriggerRef::following(reader), feed.id)],
        )
        .expect("valid registration");
    assert_eq!(
        world.host.sql_read(id, reader, feed),
        SqlRead::VersionInsufficient { have: 0, need: 2 }
    );

    world.deliver("source");
    world.settle();
    assert_eq!(world.host.sql_status(id).expect("status").revision, 1);
    assert_eq!(
        world.host.sql_read(id, reader, feed),
        SqlRead::VersionInsufficient { have: 1, need: 2 },
        "revision 1 is below the consumer's floor and its old text is never served"
    );

    world.deliver("source");
    world.settle();
    let status = world.host.sql_status(id).expect("status");
    assert_eq!(status.revision, 2);
    assert!(status.runs >= 1);
    match world.host.sql_read(id, reader, feed) {
        SqlRead::Ready { text, version } => {
            assert_eq!(text, "[[2]]");
            assert_eq!(version.revision, 2);
        }
        other => panic!("expected Ready at the floor, got {other:?}"),
    }
}

#[test]
fn host_sql_rebind_resets_old_generation_and_revoke_stops_reads() {
    let mut world = World::new(ScriptedTransport::repeating(successful_script("alpha")));
    let first = world.register(0, text_trigger("first"));
    let reader = world.register(1, sql_reader_trigger("reader"));
    let second = world.register(2, text_trigger("second"));
    let feed = first_feed(&world.host, reader);
    let consumers = [Consumer::text(TriggerRef::following(reader), feed.id)];
    let id = world
        .host
        .sql_register(
            TriggerRef::following(first),
            "SELECT count(*) FROM checkpoints",
            8,
            0,
            &consumers,
        )
        .expect("valid registration");

    world.deliver("first");
    world.settle();
    assert_eq!(world.host.sql_status(id).expect("status").revision, 1);
    assert_eq!(read_ready_text(&world.host, id, reader, feed), "[[1]]");

    world
        .host
        .sql_rebind(id, TriggerRef::following(second))
        .expect("Host may rebind its own Program");
    let rebound = world.host.sql_status(id).expect("rebound status");
    assert_eq!(rebound.source, TriggerRef::following(second));
    assert_eq!(rebound.revision, 0, "a rebind empties the old window");
    assert_eq!(rebound.pending, 0);
    assert_eq!(rebound.version.expect("baseline version").revision, 0);
    assert_eq!(
        read_ready_text(&world.host, id, reader, feed),
        "[[0]]",
        "the previous source's rows are never served after a rebind"
    );

    // A commit by the old source no longer matches the rebound Program.
    world.deliver("first");
    world.settle();
    assert_eq!(world.host.sql_status(id).expect("status").revision, 0);
    assert_eq!(read_ready_text(&world.host, id, reader, feed), "[[0]]");

    // The new source's commit enters the window and advances the version.
    world.deliver("second");
    world.settle();
    assert_eq!(world.host.sql_status(id).expect("status").revision, 1);
    assert_eq!(read_ready_text(&world.host, id, reader, feed), "[[1]]");

    assert!(world.host.sql_revoke(id));
    assert!(!world.host.sql_revoke(id));
    assert_eq!(world.host.sql_status(id), None);
    assert_eq!(world.host.sql_read(id, reader, feed), SqlRead::Unknown);
    assert_eq!(
        world.host.sql_rebind(id, TriggerRef::following(second)),
        Err(Reject::Unknown)
    );
    world.deliver("second");
    world.settle();
    assert_eq!(world.host.sql_status(id), None);
    assert_eq!(world.host.sql_read(id, reader, feed), SqlRead::Unknown);
    assert!(!world.host.sql_revoke(SqlId(99)));
}
