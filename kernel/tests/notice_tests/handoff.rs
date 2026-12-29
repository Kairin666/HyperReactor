//! Durable new-self and sleep handoffs through the Host and scripted transport.
use super::*;
use hyperreactor_kernel::host::{
    config::{ArchiveMode, CheckpointMode},
    llm,
};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

struct Durable(PathBuf);

impl Durable {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "hr-child-prefix-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn config(&self) -> HostConfig {
        let mut c = HostConfig::default();
        c.tools.enabled = false;
        c.archive.mode = Some(ArchiveMode::Durable);
        c.archive.path = Some(self.0.join("archive.sqlite").to_string_lossy().into_owned());
        c.checkpoint.mode = CheckpointMode::Durable;
        c.checkpoint.path = Some(self.0.join("state.json").to_string_lossy().into_owned());
        c
    }

    fn snapshot(&self) -> Value {
        serde_json::from_slice(&fs::read(self.0.join("state.json")).unwrap()).unwrap()
    }
}

impl Drop for Durable {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn event(channel: &str) -> Event {
    Event::ExternalChannel {
        channel: channel.into(),
    }
}

fn start_handoff(dir: &Durable, anchored: bool) -> (Rig, Handle, Option<i64>, u64) {
    let mut scripts = Vec::new();
    if anchored {
        scripts.push(vec![text("BASE_MARK"), completed()]);
    }
    let command = r#"new self {"source":{"kind":"external","external":{"channel":"child"}},"input":{"blocks":[{"kind":"text","text":"CHILD_START"}]},"limits":{"max_fires":5,"expires_at_us":900000000},"lifecycle":{"renew_mode":"auto"}}"#;
    scripts.push(vec![
        tg_line("create", command),
        text("HANDOFF_MARK"),
        completed(),
    ]);
    scripts.push(vec![text("LATER_PARENT_MARK"), completed()]);
    let mut rig = Rig::new_with_config(scripts, NOW, dir.config());
    let mut config = model(Protocol::Functions);
    config.lifecycle.renew_mode = RenewMode::Auto;
    config.source.external = Some(ExternalSpec {
        channel: "parent".into(),
    });
    let parent = rig.register(0, Ring::System, config);
    let base = anchored.then(|| {
        assert_eq!(rig.host.deliver(event("parent"), NOW), 1);
        rig.settle_at(NOW);
        let node = wait_head(&mut rig.host, parent, NOW);
        let point = rig.host.archive().prefix(node).unwrap();
        assert!(
            rig.host
                .kernel_mut()
                .retarget_prompt_from(parent, point, Some(node))
        );
        node
    });
    let now = NOW + 100_000;
    assert_eq!(rig.host.deliver(event("parent"), now), 1);
    (rig, parent, base, now)
}

fn committed_child(dir: &Durable, anchored: bool) -> (Rig, Handle, Option<i64>, i64) {
    let (mut rig, parent, base, now) = start_handoff(dir, anchored);
    rig.settle_at(now);
    let child = rig.host.harness().resolve("T2").unwrap();
    let head = wait_head(&mut rig.host, parent, now);
    assert_ne!(base, Some(head));
    let archived = rig.host.archive().prefix(head).unwrap();
    assert!(
        archived
            .items()
            .any(|item| item.to_string().contains("HANDOFF_MARK"))
    );
    rig.host.checkpoint_now().unwrap();
    (rig, child, base, head)
}

// Pause the real writer between two batches, without holding the SQLite
// write lock needed by unrelated Host bookkeeping.
fn pause_writer(host: &mut Host) -> std::sync::mpsc::Sender<()> {
    use std::sync::{Mutex, mpsc};
    let (entered, ready) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let gate = Mutex::new(Some(resume));
    host.archive_mut().set_wake_notifier(Some(Arc::new(move || {
        if let Some(resume) = gate.lock().unwrap().take() {
            let _ = entered.send(());
            let _ = resume.recv_timeout(Duration::from_secs(10));
        }
    })));
    let marker = hyperreactor_kernel::prompt::CachePoint::committed(
        vec![json!({"role":"user", "content":"gate"})],
        vec![],
        hyperreactor_kernel::inference::Protocol::Functions,
    )
    .unwrap();
    host.archive().commit(None, marker).unwrap();
    ready.recv_timeout(Duration::from_secs(5)).unwrap();
    release
}

#[test]
fn a_slow_writer_does_not_publish_a_partial_handoff_or_enqueue_twice() {
    enum Outcome {
        Publish,
        Cancel,
        Timeout,
        Edit,
        Revoke,
    }
    for outcome in [
        Outcome::Publish,
        Outcome::Cancel,
        Outcome::Timeout,
        Outcome::Edit,
        Outcome::Revoke,
    ] {
        let dir = Durable::new();
        let (mut rig, parent, base, now) = start_handoff(&dir, true);
        let host = &mut rig.host;
        let original = base.unwrap();
        let release = pause_writer(host);
        let before = host.archive().writer_watermark().0;
        let version = host.archive().head_version(Some(parent));
        for _ in 0..1000 {
            host.step(now);
            if host.archive().writer_watermark().0 != before {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(host.archive().writer_watermark().0, before + 1);
        let round = &host.llm_rounds()[0];
        let id = round.id;
        assert_eq!(round.state, llm::ModelState::Committing);
        assert!(!round.can_advance(host.kernel()));
        for _ in 0..3 {
            host.step(now);
        }
        assert_eq!(host.archive().head_version(Some(parent)), version);
        assert_eq!(host.archive().head(Some(parent)), Some(original));
        host.checkpoint_now().unwrap();
        let snapshot = dir.snapshot();
        assert!(!snapshot.to_string().contains("HANDOFF_MARK"));
        assert_eq!(snapshot["payload"]["kernel"]["slots"][1]["rights"], 0);
        if matches!(outcome, Outcome::Timeout) {
            llm::pump(host, now + 1_000_001);
        }
        release.send(()).unwrap();
        assert!(host.archive().await_writes(Duration::from_secs(5)));
        // The writer can finish between steps. A checkpoint taken now
        // must still describe the old publication in its entirety.
        assert_eq!(host.archive().head(Some(parent)), Some(original));
        host.checkpoint_now().unwrap();
        let saved = dir.snapshot();
        assert_eq!(saved["payload"]["archive"]["heads"][0]["node"], original);
        assert_eq!(saved["payload"]["kernel"]["slots"][1]["rights"], 0);
        let mut expected = original;
        match outcome {
            Outcome::Cancel => llm::cancel_round(host, id, "cancel during handoff", now),
            Outcome::Revoke => assert!(
                host.kernel_mut()
                    .revoke(None, parent, Rights::COMMIT, |_, _, _| true)
            ),
            Outcome::Edit => {
                let alternative = hyperreactor_kernel::prompt::CachePoint::committed(
                    vec![json!({"role":"user", "content":"EDIT_MARK"})],
                    vec![],
                    hyperreactor_kernel::inference::Protocol::Functions,
                )
                .unwrap();
                expected = host.archive_mut().save(Some(parent), &alternative).unwrap();
            }
            _ => {}
        }
        let end = now + 1_000_002;
        rig.settle_at(end);
        assert_eq!(rig.host.archive().writer_watermark().0, before + 1);
        assert_eq!(rig.transport.requests().len(), 2);
        let published = matches!(outcome, Outcome::Publish);
        assert_eq!(
            rig.events(&EventKind::RoundCommitted).len(),
            1 + usize::from(published)
        );
        let current = rig.host.archive().head(Some(parent)).unwrap();
        if published {
            assert_ne!(current, original);
            let recipe = &dir.snapshot()["payload"]["kernel"]["slots"][1]["recipe"];
            assert_eq!(recipe["prefix_node"], current);
        } else {
            assert_eq!(current, expected);
            assert_eq!(rig.host.deliver(event("child"), end), 0);
        }
    }
}

#[test]
fn inspection_and_recovery_reject_out_of_range_or_ambiguous_handoffs() {
    use hyperreactor_kernel::host::recovery::inspect_recovery_checkpoint;
    let dir = Durable::new();
    let (rig, _, _, head) = committed_child(&dir, true);
    drop(rig);
    let path = dir.0.join("state.json");
    let saved = hyperreactor_kernel::checkpoint::decode_envelope(&fs::read(&path).unwrap())
        .unwrap()
        .payload;
    for node in [0, saved.archive.visible_version + 1, head] {
        let mut invalid = saved.clone();
        let recipe = invalid.kernel.slots[1].recipe.as_mut().unwrap();
        recipe.prefix_node = Some(node);
        if node == head {
            recipe.fresh_items = Some(vec![]);
        }
        let bytes = serde_json::to_vec(&invalid.seal().unwrap()).unwrap();
        fs::write(&path, &bytes).unwrap();
        let mut config = dir.config();
        config.security.policy = open_policy();
        let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
        deps.clock = Arc::new(ManualClock::new(NOW + 600_000));
        for error in [
            inspect_recovery_checkpoint(&config, &[]).err().unwrap(),
            Host::try_new(config, deps).err().unwrap(),
        ] {
            assert!(error.contains("prefix node"), "{error}");
        }
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
}

#[test]
fn legacy_recipes_still_read_the_original_anchor_without_a_new_field() {
    let dir = Durable::new();
    let (rig, child, base, _) = committed_child(&dir, true);
    drop(rig);
    let path = dir.0.join("state.json");
    let mut legacy = hyperreactor_kernel::checkpoint::decode_envelope(&fs::read(&path).unwrap())
        .unwrap()
        .payload;
    for slot in &mut legacy.kernel.slots {
        if let Some(recipe) = slot.recipe.as_mut() {
            recipe.prefix_node = None;
        }
    }
    legacy.archive.visible_version = 0;
    fs::write(&path, serde_json::to_vec(&legacy.seal().unwrap()).unwrap()).unwrap();
    assert!(!dir.snapshot().to_string().contains("prefix_node"));
    let now = NOW + 600_000;
    let mut rig = Rig::new_with_config(vec![vec![text("done"), completed()]], now, dir.config());
    assert_eq!(
        dir.snapshot()["payload"]["kernel"]["slots"][1]["recipe"]["anchor_node"],
        json!(base)
    );
    rig.host.resume_recovered(child).unwrap();
    assert_eq!(rig.host.deliver(event("child"), now), 1);
    rig.settle_at(now);
    let input = request_text(&rig.transport.requests()[0]);
    assert!(input.contains("BASE_MARK"));
    assert!(!input.contains("HANDOFF_MARK"));
}

#[test]
fn a_fresh_parent_hands_off_without_copying_the_conversation_into_state() {
    let dir = Durable::new();
    let (rig, _, _, head) = committed_child(&dir, false);
    let saved = dir.snapshot();
    assert!(!saved.to_string().contains("HANDOFF_MARK"));
    let recipe = &saved["payload"]["kernel"]["slots"][1]["recipe"];
    assert!(recipe["anchor_node"].is_null());
    assert_eq!(recipe["prefix_node"], head);
    drop(rig);
}

#[test]
fn a_sleep_child_recovers_the_parent_receipt_and_its_original_deadline() {
    let dir = Durable::new();
    let mut rig = Rig::new_with_config(
        vec![vec![tg_sleep("c1", 800), text("PARENT_OUTPUT"), completed()]],
        NOW,
        dir.config(),
    );
    rig.register(0, Ring::System, model(Protocol::Functions));
    assert_eq!(rig.host.deliver(event("parent"), NOW), 1);
    rig.settle_at(NOW);
    let child = rig.host.harness().resolve("T2").unwrap();
    rig.host.checkpoint_now().unwrap();
    assert!(!dir.snapshot().to_string().contains("PARENT_OUTPUT"));
    drop(rig);
    let mut rig = Rig::new_with_config(
        vec![vec![text("awake"), completed()]],
        NOW + 400_000,
        dir.config(),
    );
    rig.host.resume_recovered(child).unwrap();
    rig.settle_at(NOW + 799_000);
    assert!(rig.transport.requests().is_empty());
    rig.settle_at(NOW + 800_000);
    let requests = rig.transport.requests();
    assert_eq!(requests.len(), 1);
    assert_sleep_receipt(&requests[0].input);
    assert_eq!(request_text(&requests[0]).matches("PARENT_OUTPUT").count(), 1);
    assert_eq!(
        rig.host.kernel().state(child).unwrap().status(),
        Status::Exhausted
    );
}

#[test]
fn a_recovered_child_gets_the_exact_commit_and_its_paired_receipt() {
    for anchored in [true, false] {
        let dir = Durable::new();
        let (mut rig, child, base, head) = committed_child(&dir, anchored);
        // The child belongs to a particular parent commit. A later one
        // must not replace that prefix during checkpoint or recovery.
        let later = NOW + 200_000;
        assert_eq!(rig.host.deliver(event("parent"), later), 1);
        rig.settle_at(later);
        let parent = rig.host.harness().resolve("T1").unwrap();
        assert!(rig.host.archive().head(Some(parent)).unwrap() > head);
        assert!(!dir.snapshot().to_string().contains("LATER_PARENT_MARK"));
        drop(rig);
        let saved = dir.snapshot();
        let recipe = &saved["payload"]["kernel"]["slots"][1]["recipe"];
        assert_eq!(recipe["anchor_node"], json!(base));
        assert_eq!(recipe["prefix_node"], head);
        let now = NOW + 600_000;
        let mut rig = Rig::new_with_config(vec![vec![text("CHILD_OUTPUT"), completed()]], now, dir.config());
        assert_eq!(rig.host.deliver(event("child"), now), 0);
        assert!(rig.transport.requests().is_empty());
        rig.host.resume_recovered(child).unwrap();
        assert_eq!(rig.host.deliver(event("child"), now), 1);
        rig.settle_at(now);
        let requests = rig.transport.requests();
        assert_eq!(requests.len(), 1);
        let input = &requests[0].input;
        let text = request_text(&requests[0]);
        assert!(text.contains("CHILD_START"));
        assert_eq!(text.contains("BASE_MARK"), anchored);
        assert_eq!(text.matches("HANDOFF_MARK").count(), 1);
        assert!(!text.contains("LATER_PARENT_MARK"));
        for kind in ["function_call", "function_call_output"] {
            assert_eq!(
                input
                    .iter()
                    .filter(|item| item["type"] == kind && item["call_id"] == "create")
                    .count(),
                1
            );
        }
        let recipe = &dir.snapshot()["payload"]["kernel"]["slots"][1]["recipe"];
        assert_eq!(recipe["anchor_node"], json!(base));
        let child_head = rig.host.archive().head(Some(child)).unwrap();
        assert_ne!(child_head, head);
        assert_eq!(recipe["prefix_node"], child_head);
        assert!(!dir.snapshot().to_string().contains("CHILD_OUTPUT"));
    }
}
