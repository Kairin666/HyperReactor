//! W5-4 AnyMatching recovery fences exercised through a real durable Host:
//! checkpoint -> restart -> blocked same-TaskKey selection -> explicit operator
//! resolve/confirm/release, repeated restart, legacy snapshots and fail-closed
//! malformed/over-limit fence snapshots.
#![cfg(feature = "sqlite")]

use hyperreactor_kernel::{
    Handle, Rights, Ring,
    adapter::Candidate,
    checkpoint::{
        ANY_FENCE_CHECKPOINT_VERSION, AnyFenceCheckpoint, AnyFencePendingCheckpoint,
        AnyFenceQuarantineCheckpoint, AnyFenceReasonCheckpoint, AnyFenceTaskCheckpoint,
        CheckpointEnvelope, CheckpointPayload, decode_envelope,
    },
    contract::{
        TriggerConfig,
        config::{ExternalSpec, RpmClass, SourceKind, TargetKind},
    },
    host::{
        Host, HostDeps, ManualClock,
        any_lifecycle::{AnyTaskDecision, AnyTaskRefusal},
        config::{ArchiveMode, CheckpointMode, HostConfig},
        program::tools::task_hash,
        testing::{ActScript, RecordingDevice, scene},
    },
    obs::EventKind,
    security::{Mode, Rule},
    targets::{LedgerStats, QuarantineReason, Resolution, Scene, TaskKey},
    triggers::Event,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

const NOW: u64 = 2_000_000;
static NEXT_DIR: AtomicU64 = AtomicU64::new(1);

struct World {
    host: Host,
    device: Arc<RecordingDevice>,
    clock: Arc<ManualClock>,
    caller: Handle,
    dir: PathBuf,
}

fn fresh_dir(label: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "hr-any-recovery-{}-{}-{}-{}",
        std::process::id(),
        NEXT_DIR.fetch_add(1, Ordering::SeqCst),
        label,
        stamp
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn durable_tools(dir: &Path) -> HostConfig {
    let mut cfg = HostConfig::default();
    cfg.archive.mode = Some(ArchiveMode::Durable);
    cfg.archive.path = Some(dir.join("archive.sqlite").to_string_lossy().into_owned());
    cfg.checkpoint.mode = CheckpointMode::Durable;
    cfg.checkpoint.path = Some(dir.join("state.json").to_string_lossy().into_owned());
    cfg.tools.any_slot = Some(3);
    cfg.tools.track_slot = Some(5);
    cfg
}

impl World {
    fn open(mut config: HostConfig, dir: PathBuf, restored: Option<Handle>) -> Self {
        let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
        config.concurrency.slots = 8;
        for rule in [
            Rule::TargetIdentity,
            Rule::HitTestMissing,
            Rule::HitTestFailed,
            Rule::UnidentifiedTarget,
        ] {
            config.security.policy.set(rule, Mode::Off);
        }
        let mut deps = HostDeps::new(device.clone());
        let clock = Arc::new(ManualClock::new(NOW));
        deps.clock = clock.clone();
        let mut host = Host::try_new(config, deps).expect("start a durable tool host");
        let caller = match restored {
            Some(handle) => handle,
            None => {
                let mut caller = TriggerConfig::default();
                caller.source.kind = SourceKind::External;
                caller.source.external = Some(ExternalSpec {
                    channel: "caller".to_owned(),
                });
                caller.target.kind = TargetKind::Llm;
                caller.limits.budget.rpm_class = RpmClass::Shared;
                caller.limits.expires_at_us = Some(u64::MAX / 2);
                host.register(0, Ring::Reactor, Rights::ALL, Arc::new(caller), NOW)
                    .expect("the caller instance registers")
            }
        };
        for _ in 0..500 {
            if host.scene().observed {
                break;
            }
            host.step(NOW);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(host.scene().observed, "the host observed the scene");
        Self {
            host,
            device,
            clock,
            caller,
            dir,
        }
    }

    fn turn(&mut self) -> hyperreactor_kernel::Turn {
        self.host
            .kernel_mut()
            .trigger(
                self.caller,
                Event::ExternalChannel {
                    channel: "caller".to_owned(),
                },
                self.clock.now(),
                || true,
            )
            .expect("the caller round starts")
    }

    fn step(&mut self) {
        let now = self.clock.advance(1_000);
        self.host.step(now);
    }

    fn candidates(&mut self, epoch: u64) {
        let items = vec![
            Candidate {
                object_id: 1,
                kind: "button".to_owned(),
                label: "Go".to_owned(),
                x: 100,
                y: 100,
                w: 40,
                h: 20,
                selected: false,
                generation: 1,
            },
            Candidate {
                object_id: 2,
                kind: "button".to_owned(),
                label: "Stop".to_owned(),
                x: 300,
                y: 200,
                w: 40,
                h: 20,
                selected: false,
                generation: 1,
            },
        ];
        let scene = Scene {
            namespace: 0,
            epoch,
        };
        self.host
            .tools_mut()
            .set_candidates(&items, scene, self.clock.now(), 1.0);
    }

    fn acts(&self) -> Vec<hyperreactor_kernel::adapter::ActRequest> {
        self.device.acts()
    }

    fn cleanup(self) {
        let dir = self.dir.clone();
        drop(self);
        let _ = std::fs::remove_dir_all(dir);
    }
}

fn pump_until(world: &mut World, mut done: impl FnMut(&World) -> bool) -> bool {
    for _ in 0..800 {
        if done(world) {
            return true;
        }
        world.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    done(world)
}

fn selector_send(world: &mut World, args: Value) {
    let turn = world.turn();
    let call = world
        .host
        .signal_tool("any", &turn, args, world.clock.now() + 1);
    assert!(
        call.is_some(),
        "the call reaches the restored any tool Trigger"
    );
    let settled = pump_until(world, |world| world.host.rounds().is_empty());
    assert!(
        settled && world.host.rounds().is_empty(),
        "the tool round settles"
    );
    world.host.kernel_mut().fail(turn);
}

fn lifecycle_task(name: &str) -> TaskKey {
    TaskKey {
        scope: 0,
        id: task_hash(name),
    }
}

fn lifecycle_events(world: &World, name: &str) -> Vec<Value> {
    world
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::Other(name.to_owned()))
        .map(|event| event.data)
        .collect()
}

fn open_host(cfg: &HostConfig) -> Result<Host, String> {
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let mut deps = HostDeps::new(device);
    let clock = Arc::new(ManualClock::new(NOW));
    deps.clock = clock;
    Host::try_new(cfg.clone(), deps)
}

fn state_path(dir: &Path) -> PathBuf {
    dir.join("state.json")
}

#[test]
fn restored_any_fences_block_same_task_members_until_explicit_operator_disposition() {
    let dir = fresh_dir("main");
    let cfg = durable_tools(&dir);
    let mut world = World::open(cfg.clone(), dir.clone(), None);
    let caller = world.caller;
    world.candidates(1);

    // Task A: confirmed success -> consumed fence.
    selector_send(
        &mut world,
        json!({"task":"recover-consumed-secret-text","count":1,"selector":{"ids":[1]}}),
    );
    let consumed_key = lifecycle_task("recover-consumed-secret-text");
    let consumed_stats = world.host.any_task_stats(consumed_key);
    assert_eq!(
        (
            consumed_stats.consumed,
            consumed_stats.quarantined,
            consumed_stats.held
        ),
        (1, 0, 0),
        "{consumed_stats:?}"
    );
    assert_eq!(world.acts().len(), 1);

    // Task B: lost receipt -> quarantine with original reason and since.
    world
        .device
        .script([ActScript::uncertain("simulated uncertain receipt")]);
    selector_send(
        &mut world,
        json!({"task":"recover-uncertain-task","count":1,"selector":{"ids":[2]}}),
    );
    let uncertain_key = lifecycle_task("recover-uncertain-task");
    let uncertain_before = world.host.any_task_quarantined(uncertain_key);
    assert_eq!(uncertain_before.len(), 1);
    assert_eq!(uncertain_before[0].reason, QuarantineReason::Uncertain);
    assert_eq!(
        (
            uncertain_before[0].id.namespace,
            uncertain_before[0].id.object,
            uncertain_before[0].id.generation
        ),
        (0, 2, 1)
    );

    // Task D: one quarantine and one consumed entry under the same key, for a
    // whole-key release of a mixed recovered fence.
    world
        .device
        .script([ActScript::uncertain("release-task uncertain")]);
    selector_send(
        &mut world,
        json!({"task":"recover-release-task","count":1,"selector":{"ids":[1]}}),
    );
    selector_send(
        &mut world,
        json!({"task":"recover-release-task","count":1,"selector":{"ids":[2]}}),
    );
    let release_key = lifecycle_task("recover-release-task");
    let mixed = world.host.any_task_stats(release_key);
    assert_eq!(
        (mixed.consumed, mixed.quarantined, mixed.held),
        (1, 1, 0),
        "{mixed:?}"
    );

    // Task C: a lease still held in flight at checkpoint time (no host receipt).
    world.device.hold_acts(true);
    let turn = world.turn();
    let now = world.clock.now();
    let (_round, _reply) = world
        .host
        .signal_tool(
            "any",
            &turn,
            json!({"task":"recover-inflight-task","count":1,"selector":{"ids":[1]}}),
            now + 1,
        )
        .expect("the any tool round starts");
    assert!(
        pump_until(&mut world, |world| world.device.held_tickets().len() == 1),
        "the started device action is held without a report"
    );
    let inflight_key = lifecycle_task("recover-inflight-task");
    let held = world.host.any_task_stats(inflight_key);
    assert_eq!(
        (held.consumed, held.quarantined, held.held),
        (0, 0, 1),
        "{held:?}"
    );
    let original_acts = world.acts().len();
    assert_eq!(
        original_acts, 5,
        "four settled calls plus the held in-flight action"
    );

    // An operator capability is host-local and intentionally not persisted.
    let stale_operator = world
        .host
        .authorize_any_task_operator("pre-restart-operator")
        .expect("a valid actor token");

    let revision = world
        .host
        .checkpoint_now()
        .expect("explicit durable checkpoint");
    let raw = std::fs::read_to_string(state_path(&dir)).unwrap();
    for secret in [
        "recover-consumed-secret-text",
        "recover-uncertain-task",
        "recover-release-task",
        "recover-inflight-task",
        "\"label\":\"Go\"",
        "\"label\":\"Stop\"",
    ] {
        assert!(
            !raw.contains(secret),
            "checkpoint leaked raw task/candidate text: {secret}"
        );
    }
    let envelope = decode_envelope(raw.as_bytes()).expect("checkpoint decodes");
    assert_eq!(envelope.payload.revision, revision);
    let saved_at = envelope.payload.saved_at_us;
    let snapshot = envelope
        .payload
        .host
        .any_fences
        .clone()
        .expect("the checkpoint carries Any fences");
    assert_eq!(snapshot.version, ANY_FENCE_CHECKPOINT_VERSION);
    assert_eq!(snapshot.captured_us, saved_at);
    assert_eq!(
        snapshot.pending.len(),
        1,
        "the held lease is persisted as pending"
    );
    assert_eq!(
        snapshot.tasks.len(),
        3,
        "A, B and D have task fences; C is pending because its lease is still in flight"
    );
    drop(world);

    // First restart: fences are visible before any new operator capability or
    // scene observation. Re-checkpointing must carry them forward again.
    let mut first = World::open(cfg.clone(), dir.clone(), Some(caller));
    assert!(
        first.acts().is_empty(),
        "restart does not replay any old effect"
    );
    let report = first
        .host
        .recovery_report()
        .expect("recovery report")
        .clone();
    assert!(report.recovered);
    assert_eq!(
        (
            report.restored_any_tasks,
            report.restored_any_consumed,
            report.restored_any_quarantined,
            report.restored_any_pending
        ),
        (4, 2, 3, 1),
        "four fences, two consumed entries, two quarantines plus one pending lease"
    );
    assert_eq!(first.host.any_task_stats(consumed_key).consumed, 1);
    assert_eq!(first.host.any_task_stats(consumed_key).quarantined, 0);
    assert_eq!(
        first.host.any_task_quarantined(uncertain_key),
        uncertain_before
    );
    let converted = first.host.any_task_quarantined(inflight_key);
    assert_eq!(converted.len(), 1);
    assert_eq!(
        (
            converted[0].id.namespace,
            converted[0].id.object,
            converted[0].id.generation
        ),
        (0, 1, 1)
    );
    assert_eq!(converted[0].reason, QuarantineReason::Uncertain);
    assert_eq!(converted[0].since_us, saved_at);
    assert_eq!(
        first.host.any_task_stats(inflight_key).held,
        0,
        "no lease was re-reserved"
    );
    assert_eq!(first.host.any_quarantined().len(), 3);
    let mixed_first = first.host.any_task_stats(release_key);
    assert_eq!((mixed_first.consumed, mixed_first.quarantined), (1, 1));
    assert_eq!(
        first
            .host
            .any_task_release(&stale_operator, consumed_key, first.clock.now()),
        Err(AnyTaskRefusal::Unauthorized),
        "a pre-restart operator capability is not valid on the restored Host"
    );
    assert_eq!(
        first.host.any_task_stats(consumed_key).consumed,
        1,
        "unauthorized refusal changes nothing"
    );
    first
        .host
        .checkpoint_now()
        .expect("re-checkpoint after restore");
    drop(first);

    // Second restart: re-checkpointed fences are still present and the converted
    // pending lease remains a quarantine with its original recovery time.
    let mut world = World::open(cfg.clone(), dir.clone(), Some(caller));
    assert!(
        world.acts().is_empty(),
        "repeated restart does not replay or re-reserve"
    );
    let report2 = world
        .host
        .recovery_report()
        .expect("recovery report")
        .clone();
    assert_eq!(
        (
            report2.restored_any_tasks,
            report2.restored_any_consumed,
            report2.restored_any_quarantined,
            report2.restored_any_pending
        ),
        (4, 2, 3, 0),
        "pending became an explicit quarantine before the second save"
    );
    assert_eq!(world.host.any_task_stats(consumed_key).consumed, 1);
    assert_eq!(
        world.host.any_task_quarantined(uncertain_key),
        uncertain_before
    );
    let converted = world.host.any_task_quarantined(inflight_key);
    assert_eq!(converted.len(), 1);
    assert_eq!(converted[0].reason, QuarantineReason::Uncertain);
    assert_eq!(
        converted[0].since_us, saved_at,
        "recovery time survives re-checkpoint"
    );
    let mixed_second = world.host.any_task_stats(release_key);
    assert_eq!((mixed_second.consumed, mixed_second.quarantined), (1, 1));

    // The first new Scene after recovery must not clear the recovered fences.
    world.clock.set(saved_at + 10_000);
    world.candidates(2);
    world.step();
    assert!(
        world.acts().is_empty(),
        "scene observation alone never acts"
    );
    assert_eq!(world.host.any_task_stats(consumed_key).consumed, 1);
    assert_eq!(
        world.host.any_task_quarantined(uncertain_key),
        uncertain_before
    );
    assert_eq!(world.host.any_task_quarantined(inflight_key).len(), 1);
    assert_eq!(world.host.any_task_stats(release_key).quarantined, 1);

    world
        .host
        .resume_recovered(caller)
        .expect("resume caller explicitly");
    let any_tool = world.host.tool_handle("any").expect("restored any binding");
    world
        .host
        .resume_recovered(any_tool)
        .expect("resume any tool explicitly");
    assert_eq!(
        world.host.kernel().state(any_tool).unwrap().status(),
        hyperreactor_kernel::contract::Status::Running
    );

    // Same TaskKey + same recovered member: the existing fence blocks selection.
    let before_blocked = world.acts().len();
    selector_send(
        &mut world,
        json!({"task":"recover-consumed-secret-text","count":1,"selector":{"ids":[1]}}),
    );
    selector_send(
        &mut world,
        json!({"task":"recover-uncertain-task","count":1,"selector":{"ids":[2]}}),
    );
    selector_send(
        &mut world,
        json!({"task":"recover-inflight-task","count":1,"selector":{"ids":[1]}}),
    );
    selector_send(
        &mut world,
        json!({"task":"recover-release-task","count":1,"selector":{"ids":[1]}}),
    );
    assert_eq!(
        world.acts().len(),
        before_blocked,
        "recovered consumed/quarantine fences block every matching TaskKey/member without acting"
    );

    // A different TaskKey may still select an unfenced member: fences are per
    // logical task, and ordinary Any selection is not disabled globally.
    selector_send(
        &mut world,
        json!({"task":"fresh-task-after-restore","count":1,"selector":{"ids":[1]}}),
    );
    assert_eq!(
        world.acts().len(),
        before_blocked + 1,
        "an unrelated task clicks normally"
    );
    assert_eq!(
        world
            .host
            .any_task_stats(lifecycle_task("fresh-task-after-restore"))
            .consumed,
        1
    );
    assert_eq!(
        world.host.any_task_stats(consumed_key).consumed,
        1,
        "other task did not touch the fence"
    );

    // Operator disposition: no implicit confirm/replay happened on restart.
    let stale_events_before = lifecycle_events(&world, "tool.quarantine_resolved").len();
    assert_eq!(
        stale_events_before, 0,
        "restore publishes no fresh resolution"
    );
    let operator = world
        .host
        .authorize_any_task_operator("post-restart-operator")
        .expect("fresh operator capability after restart");
    assert_eq!(
        world
            .host
            .any_task_release(&stale_operator, release_key, world.clock.now()),
        Err(AnyTaskRefusal::Unauthorized),
        "revoked/foreign capability cannot change recovered fences"
    );
    assert_eq!(world.host.any_task_stats(release_key).quarantined, 1);

    // Consumed-only recovered key: confirm clears it; only then can the same
    // TaskKey select the old member again, and no action is sent by confirm.
    let before_confirm = world.acts().len();
    assert_eq!(
        world
            .host
            .any_task_confirm(&operator, consumed_key, world.clock.now()),
        Ok(AnyTaskDecision::Confirmed { consumed: 1 })
    );
    assert_eq!(
        world.acts().len(),
        before_confirm,
        "confirm never replays the consumed click"
    );
    let cleared = world.host.any_task_stats(consumed_key);
    assert_eq!(
        (
            cleared.consumed,
            cleared.quarantined,
            cleared.last_active_us
        ),
        (0, 0, None)
    );
    selector_send(
        &mut world,
        json!({"task":"recover-consumed-secret-text","count":1,"selector":{"ids":[1]}}),
    );
    assert_eq!(
        world.acts().len(),
        before_confirm + 1,
        "only the explicit new call acts after confirm"
    );
    assert_eq!(world.host.any_task_stats(consumed_key).consumed, 1);

    // Uncertain quarantine: confirm is refused while quarantined; resolving as
    // Consumed keeps deduplication, then confirm allows an explicit new click.
    assert_eq!(
        world
            .host
            .any_task_confirm(&operator, uncertain_key, world.clock.now()),
        Err(AnyTaskRefusal::Quarantined)
    );
    let before_resolve = world.acts().len();
    let uncertain_member = uncertain_before[0].id;
    assert_eq!(
        world.host.any_task_resolve_quarantine(
            &operator,
            uncertain_key,
            uncertain_member,
            Resolution::Consumed,
            world.clock.now(),
        ),
        Ok(AnyTaskDecision::QuarantineResolved {
            resolution: Resolution::Consumed
        })
    );
    assert_eq!(
        world.acts().len(),
        before_resolve,
        "resolution itself never acts"
    );
    let resolved_consumed = world.host.any_task_stats(uncertain_key);
    assert_eq!(
        (resolved_consumed.consumed, resolved_consumed.quarantined),
        (1, 0),
        "{resolved_consumed:?}"
    );
    assert!(world.host.any_task_quarantined(uncertain_key).is_empty());
    assert_eq!(
        world.acts().len(),
        before_resolve,
        "no automatic retry of the formerly uncertain member"
    );
    selector_send(
        &mut world,
        json!({"task":"recover-uncertain-task","count":1,"selector":{"ids":[2]}}),
    );
    assert_eq!(
        world.acts().len(),
        before_resolve,
        "Consumed keeps the resolved member deduplicated"
    );
    assert_eq!(
        world
            .host
            .any_task_confirm(&operator, uncertain_key, world.clock.now()),
        Ok(AnyTaskDecision::Confirmed { consumed: 1 })
    );
    selector_send(
        &mut world,
        json!({"task":"recover-uncertain-task","count":1,"selector":{"ids":[2]}}),
    );
    assert_eq!(
        world.acts().len(),
        before_resolve + 1,
        "the next explicit call acts after confirm"
    );
    assert_eq!(world.host.any_task_stats(uncertain_key).consumed, 1);

    // Converted pending lease: still quarantine -> resolve Released -> only a
    // later explicit invocation may select the member again.
    let before_release_resolution = world.acts().len();
    let converted_member = converted[0].id;
    let since = converted[0].since_us;
    assert_eq!(
        world.host.any_task_resolve_quarantine(
            &operator,
            inflight_key,
            converted_member,
            Resolution::Released,
            world.clock.now(),
        ),
        Ok(AnyTaskDecision::QuarantineResolved {
            resolution: Resolution::Released
        })
    );
    assert_eq!(
        world.acts().len(),
        before_release_resolution,
        "release resolution never replays held work"
    );
    let released_stats = world.host.any_task_stats(inflight_key);
    assert_eq!(
        (
            released_stats.consumed,
            released_stats.quarantined,
            released_stats.held
        ),
        (0, 0, 0)
    );
    assert!(world.host.any_task_quarantined(inflight_key).is_empty());
    selector_send(
        &mut world,
        json!({"task":"recover-inflight-task","count":1,"selector":{"ids":[1]}}),
    );
    assert_eq!(
        world.acts().len(),
        before_release_resolution + 1,
        "the explicit post-release call acts once"
    );
    assert_eq!(world.host.any_task_stats(inflight_key).consumed, 1);
    assert_eq!(
        world
            .host
            .any_task_quarantined(lifecycle_task("fresh-task-after-restore"))
            .len(),
        0
    );

    // Mixed recovered key: confirm refuses quarantine, whole-key release clears
    // both consumed and quarantined entries and never sends an effect.
    assert_eq!(
        world
            .host
            .any_task_confirm(&operator, release_key, world.clock.now()),
        Err(AnyTaskRefusal::Quarantined)
    );
    let before_mixed_release = world.acts().len();
    assert_eq!(
        world
            .host
            .any_task_release(&operator, release_key, world.clock.now()),
        Ok(AnyTaskDecision::Released {
            consumed: 1,
            quarantined: 1
        })
    );
    assert_eq!(
        world.acts().len(),
        before_mixed_release,
        "whole-key release never acts"
    );
    let released_mixed = world.host.any_task_stats(release_key);
    assert_eq!(
        (
            released_mixed.consumed,
            released_mixed.quarantined,
            released_mixed.last_active_us
        ),
        (0, 0, None)
    );
    assert!(
        world.host.any_quarantined().is_empty(),
        "all recovered quarantines are explicitly disposed"
    );
    selector_send(
        &mut world,
        json!({"task":"recover-release-task","count":1,"selector":{"ids":[1]}}),
    );
    assert_eq!(
        world.acts().len(),
        before_mixed_release + 1,
        "new explicit work after whole-key release"
    );

    // Audit events are emitted only for the explicit operator decisions and
    // carry the recovered reason/since for the converted pending lease.
    let resolve_events = lifecycle_events(&world, "tool.quarantine_resolved");
    assert_eq!(resolve_events.len(), 2, "{resolve_events:?}");
    let converted_event = resolve_events
        .iter()
        .find(|event| event["task_id"] == json!(inflight_key.id))
        .expect("converted pending resolution event");
    assert_eq!(converted_event["quarantine_reason"], json!("uncertain"));
    assert_eq!(converted_event["since_us"], json!(since));
    assert_eq!(converted_event["resolution"], json!("released"));
    assert_eq!(converted_event["actor"], json!("post-restart-operator"));
    let release_events = lifecycle_events(&world, "tool.task_released");
    assert_eq!(release_events.len(), 1, "{release_events:?}");
    assert_eq!(release_events[0]["consumed"], json!(1));
    assert_eq!(release_events[0]["quarantined"], json!(1));
    assert_eq!(release_events[0]["actor"], json!("post-restart-operator"));
    let confirm_events = lifecycle_events(&world, "tool.task_confirmed");
    assert_eq!(confirm_events.len(), 2, "{confirm_events:?}");
    world.cleanup();
}

#[test]
fn legacy_checkpoints_without_any_fences_load_and_empty_hosts_omit_the_field() {
    let dir = fresh_dir("legacy");
    let cfg = durable_tools(&dir);
    let mut original = World::open(cfg.clone(), dir.clone(), None);
    let caller = original.caller;
    // No any click happened and no Any ledger exists: the new Host still writes
    // an ordinary v1 checkpoint with no any_fences field.
    let revision = original
        .host
        .checkpoint_now()
        .expect("checkpoint without any fences");
    let raw = std::fs::read_to_string(state_path(&dir)).unwrap();
    assert!(
        !raw.contains("any_fences"),
        "empty Any state is omitted, keeping legacy shape"
    );
    let legacy: CheckpointEnvelope =
        decode_envelope(raw.as_bytes()).expect("legacy-shape checkpoint decodes");
    assert_eq!(legacy.payload.revision, revision);
    assert!(legacy.payload.host.any_fences.is_none());
    assert!(original.host.tools().candidates().is_none());
    drop(original);

    // A new binary loads the pre-fence layout with no fences and all-zero report
    // counters; it neither invents guards nor disables normal Any work.
    let mut world = World::open(cfg.clone(), dir.clone(), Some(caller));
    assert!(world.acts().is_empty());
    let report = world
        .host
        .recovery_report()
        .expect("recovery report")
        .clone();
    assert_eq!(
        (
            report.restored_any_tasks,
            report.restored_any_consumed,
            report.restored_any_quarantined,
            report.restored_any_pending
        ),
        (0, 0, 0, 0)
    );
    assert!(world.host.any_quarantined().is_empty());
    let sample = TaskKey { scope: 0, id: 1 };
    assert_eq!(world.host.any_task_stats(sample), LedgerStats::default());
    let saved_at = legacy.payload.saved_at_us;
    world.clock.set(saved_at + 10_000);
    world.candidates(1);
    world.step();
    world
        .host
        .resume_recovered(caller)
        .expect("resume caller");
    let any_tool = world.host.tool_handle("any").expect("restored any binding");
    world.host.resume_recovered(any_tool).expect("resume any");
    selector_send(
        &mut world,
        json!({"task":"legacy-fresh-work","count":1,"selector":{"ids":[1]}}),
    );
    assert_eq!(
        world.acts().len(),
        1,
        "an old checkpoint without fences leaves normal Any selection working"
    );
    assert_eq!(
        world
            .host
            .any_task_stats(lifecycle_task("legacy-fresh-work"))
            .consumed,
        1
    );
    world.cleanup();
}

fn bad_task(id: u64, consumed: Vec<[u64; 3]>) -> AnyFenceTaskCheckpoint {
    AnyFenceTaskCheckpoint {
        task: [0, id],
        consumed,
        quarantined: Vec::new(),
        last_active_us: 5_000,
    }
}

fn bad_fences(
    version: u32,
    tasks: Vec<AnyFenceTaskCheckpoint>,
    pending: Vec<AnyFencePendingCheckpoint>,
) -> AnyFenceCheckpoint {
    AnyFenceCheckpoint {
        version,
        captured_us: 5_000,
        tasks,
        pending,
    }
}

fn write_envelope(dir: &Path, payload: CheckpointPayload) {
    let envelope = payload.seal().expect("reseal tampered payload");
    let bytes = serde_json::to_vec(&envelope).expect("serialize tampered envelope");
    std::fs::write(state_path(dir), bytes).unwrap();
}

#[test]
fn malformed_or_over_limit_any_fence_checkpoints_fail_closed_without_dropping_guards() {
    let dir = fresh_dir("bad-fences");
    let cfg = durable_tools(&dir);
    let mut host = open_host(&cfg).expect("fresh durable host");
    assert!(
        host.tool_handle("any").is_some(),
        "tools enabled for the durable shape"
    );
    host.checkpoint_now().expect("write baseline checkpoint");
    drop(host);
    let valid_raw = std::fs::read(state_path(&dir)).unwrap();
    let base: CheckpointEnvelope = decode_envelope(&valid_raw).expect("baseline decodes");
    assert!(base.payload.host.any_fences.is_none());

    let too_many_tasks: Vec<AnyFenceTaskCheckpoint> = (0..=64u64)
        .map(|index| bad_task(index, vec![[0, 1, 1]]))
        .collect();
    let over_consumed = bad_task(1, (1..=4_097u64).map(|object| [0, object, 1]).collect());
    let over_quarantine = AnyFenceTaskCheckpoint {
        task: [0, 1],
        consumed: Vec::new(),
        quarantined: (1..=65u64)
            .map(|object| AnyFenceQuarantineCheckpoint {
                member: [0, object, 1],
                reason: AnyFenceReasonCheckpoint::Uncertain,
                since_us: object,
            })
            .collect(),
        last_active_us: 5_000,
    };
    let full_quarantine = AnyFenceTaskCheckpoint {
        task: [0, 1],
        consumed: Vec::new(),
        quarantined: (1..=64u64)
            .map(|object| AnyFenceQuarantineCheckpoint {
                member: [0, object, 1],
                reason: AnyFenceReasonCheckpoint::NoDeviceReport,
                since_us: object,
            })
            .collect(),
        last_active_us: 5_000,
    };
    let duplicate_pending = vec![
        AnyFencePendingCheckpoint {
            task: [0, 1],
            member: [0, 9, 1],
            expires_us: 6_000,
        },
        AnyFencePendingCheckpoint {
            task: [0, 1],
            member: [0, 9, 1],
            expires_us: 7_000,
        },
    ];
    let cases: Vec<(&str, AnyFenceCheckpoint)> = vec![
        (
            "future fence version",
            bad_fences(99, vec![bad_task(1, vec![[0, 1, 1]])], Vec::new()),
        ),
        (
            "zero fence version",
            bad_fences(0, vec![bad_task(1, vec![[0, 1, 1]])], Vec::new()),
        ),
        ("65 task keys", bad_fences(1, too_many_tasks, Vec::new())),
        (
            "4097 consumed in one task",
            bad_fences(1, vec![over_consumed], Vec::new()),
        ),
        (
            "65 quarantined in one task",
            bad_fences(1, vec![over_quarantine.clone()], Vec::new()),
        ),
        (
            "64 quarantined plus a 65th pending member",
            bad_fences(
                1,
                vec![full_quarantine],
                vec![AnyFencePendingCheckpoint {
                    task: [0, 1],
                    member: [0, 65, 1],
                    expires_us: 6_000,
                }],
            ),
        ),
        (
            "duplicate pending lease",
            bad_fences(1, Vec::new(), duplicate_pending),
        ),
        (
            "empty task fence",
            bad_fences(
                1,
                vec![AnyFenceTaskCheckpoint {
                    task: [0, 1],
                    consumed: Vec::new(),
                    quarantined: Vec::new(),
                    last_active_us: 5_000,
                }],
                Vec::new(),
            ),
        ),
        (
            "duplicate consumed identity",
            bad_fences(1, vec![bad_task(1, vec![[0, 1, 1], [0, 1, 1]])], Vec::new()),
        ),
    ];
    for (label, fences) in cases {
        let mut payload = base.payload.clone();
        payload.host.any_fences = Some(fences);
        write_envelope(&dir, payload);
        let tampered = std::fs::read(state_path(&dir)).unwrap();
        let error = open_host(&cfg)
            .err()
            .unwrap_or_else(|| panic!("{label}: invalid Any fence snapshot must fail closed"));
        assert!(
            error.contains("AnyMatching"),
            "{label}: unexpected error: {error}"
        );
        assert_eq!(
            std::fs::read(state_path(&dir)).unwrap(),
            tampered,
            "{label}: refused restore must not rewrite the checkpoint file"
        );
        let inspected = hyperreactor_kernel::host::recovery::inspect_recovery_checkpoint(&cfg, &[]);
        assert!(
            inspected.is_err(),
            "{label}: read-only inspection must also fail closed"
        );
    }

    // The untouched valid baseline still loads; a failed candidate never
    // replaced or truncated it.
    std::fs::write(state_path(&dir), &valid_raw).unwrap();
    let recovered = open_host(&cfg).expect("the original valid checkpoint still loads");
    assert!(recovered.recovery_report().is_some());
    assert_eq!(recovered.any_quarantined().len(), 0);
    drop(recovered);
    let _ = std::fs::remove_dir_all(dir);
}
