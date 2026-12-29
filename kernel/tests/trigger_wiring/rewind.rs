//! Exact rewind cycles across durable checkpoints and archive edits.
use super::*;

fn reopen_rewind(
    config: HostConfig,
    transport: &ScriptedTransport,
    now: u64,
) -> Result<Host, String> {
    let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
    deps.model = Some(Arc::new(transport.clone()));
    deps.clock = Arc::new(ManualClock::new(now));
    deps.output = Arc::new(RecordingOutput::new());
    Host::try_new(config, deps)
}

#[test]
fn rewind_after_restart_counts_commits_on_both_sides_of_the_checkpoint() {
    let (mut doc, dir) = durable_edit_doc("rewind");
    doc["triggers"][0]["context"] = json!({"follow": true, "rewind_after": 2});
    let transport = scripted();
    let (mut host, handles) = boot(doc, Arc::new(transport.clone()));
    let mut now = NOW;
    for turn in 1..=5 {
        run_round(&mut host, "go", &mut now);
        now += 10_000;
        if turn <= 2 {
            host.checkpoint_now().unwrap();
            let config = host.config().clone();
            drop(host);
            host = reopen_rewind(config, &transport, now).unwrap();
            assert_eq!(
                transport.requests().len(),
                turn,
                "recovery never replays the round"
            );
            host.resume_recovered(handles[0]).unwrap();
        }
    }
    drop(host);
    std::fs::remove_dir_all(dir).unwrap();
    let lengths: Vec<_> = transport.requests().iter().map(|r| r.input.len()).collect();
    assert_eq!(lengths, [1, 2, 1, 2, 1]);
}

#[test]
fn rewind_after_restart_returns_to_the_model_edited_prefix() {
    let (mut doc, dir) = durable_edit_doc("rewind-edited");
    doc["triggers"][0]["context"] = json!({"follow": true, "rewind_after": 2});
    let text = |s: &str| Step::Event(TransportEvent::TextDelta(s.into()));
    let end = || Step::Event(TransportEvent::Completed { usage: None });
    let transport = ScriptedTransport::new(vec![
        vec![text("OLD_ENTRY"), end()],
        vec![
            Step::Event(TransportEvent::FunctionArgsDone {
                call_id: "replace".into(),
                name: "edit".into(),
                arguments: r#"[{"Keep":1},{"Edit":[1,"CORRECTED"]}]"#.into(),
            }),
            text("AFTER_EDIT"),
            end(),
        ],
        vec![text("THIRD"), end()],
        vec![end()],
    ]);
    let (mut host, handles) = boot(doc, Arc::new(transport.clone()));
    let mut now = NOW;
    run_round(&mut host, "go", &mut now);
    run_round(&mut host, "go", &mut now);
    host.checkpoint_now().unwrap();
    let config = host.config().clone();
    drop(host);
    let mut host = reopen_rewind(config, &transport, now).unwrap();
    host.resume_recovered(handles[0]).unwrap();
    run_round(&mut host, "go", &mut now);
    run_round(&mut host, "go", &mut now);
    drop(host);
    std::fs::remove_dir_all(dir).unwrap();

    let requests = transport.requests();
    assert_eq!(requests.len(), 4);
    let third = serde_json::to_string(&requests[2].input).unwrap();
    assert!(
        third.contains("CORRECTED") && third.contains("AFTER_EDIT") && !third.contains("OLD_ENTRY")
    );
    // The edit established the cycle's new base. Discard the two later
    // commits without returning to the pre-edit branch.
    let fourth = serde_json::to_string(&requests[3].input).unwrap();
    assert!(fourth.contains("CORRECTED") && !fourth.contains("OLD_ENTRY"));
    assert!(!fourth.contains("AFTER_EDIT") && !fourth.contains("THIRD"));
}

#[test]
fn rewind_after_restart_drops_a_cycle_displaced_by_context_edit() {
    let (mut doc, dir) = durable_edit_doc("rewind-replaced");
    doc["triggers"][0]["context"] = json!({
        "follow": true, "rewind_after": 2, "edit": [{"Edit": [1, "replacement"]}]
    });
    let transport = scripted();
    let (mut host, handles) = boot(doc, Arc::new(transport.clone()));
    let mut now = NOW;
    run_round(&mut host, "go", &mut now);
    host.checkpoint_now().unwrap();
    let config = host.config().clone();
    drop(host);
    let bytes = std::fs::read(dir.join("state.json")).unwrap();
    assert!(
        !std::str::from_utf8(&bytes)
            .unwrap()
            .contains("rewind_depth")
    );
    let mut host = reopen_rewind(config, &transport, now).unwrap();
    host.resume_recovered(handles[0]).unwrap();
    run_round(&mut host, "go", &mut now);
    assert_eq!(transport.requests()[1].input[0]["content"], "replacement");
    drop(host);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn rewind_after_restart_checks_depth_and_accepts_legacy_prefixes() {
    use hyperreactor_kernel::{
        checkpoint::decode_envelope, host::recovery::inspect_recovery_checkpoint,
    };
    let (mut doc, dir) = durable_edit_doc("rewind-depth");
    doc["triggers"][0]["context"] = json!({"follow": true, "rewind_after": 2});
    let transport = scripted();
    let (mut host, handles) = boot(doc, Arc::new(transport.clone()));
    let mut now = NOW;
    run_round(&mut host, "go", &mut now);
    host.checkpoint_now().unwrap();
    let config = host.config().clone();
    drop(host);
    let planned = config.resolve(NOW).unwrap().triggers;
    let path = dir.join("state.json");
    let saved = decode_envelope(&std::fs::read(&path).unwrap())
        .unwrap()
        .payload;
    assert_eq!(
        saved.kernel.slots[0].recipe.as_ref().unwrap().rewind_depth,
        Some(1)
    );
    assert!(
        inspect_recovery_checkpoint(&config, &planned)
            .unwrap()
            .is_some()
    );

    // Depth two is within the contract's bound, but this prefix only has
    // one structural ancestor. Neither restore nor inspection may guess.
    for depth in [0, 2, 100] {
        let mut invalid = saved.clone();
        invalid.kernel.slots[0]
            .recipe
            .as_mut()
            .unwrap()
            .rewind_depth = Some(depth);
        let bytes = serde_json::to_vec(&invalid.seal().unwrap()).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        for error in [
            inspect_recovery_checkpoint(&config, &planned)
                .err()
                .unwrap(),
            reopen_rewind(config.clone(), &transport, now)
                .err()
                .unwrap(),
        ] {
            assert!(error.contains("rewind depth"), "{error}");
        }
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    let mut legacy = saved;
    legacy.kernel.slots[0].recipe.as_mut().unwrap().rewind_depth = None;
    let bytes = serde_json::to_vec(&legacy.seal().unwrap()).unwrap();
    assert!(
        !std::str::from_utf8(&bytes)
            .unwrap()
            .contains("rewind_depth")
    );
    std::fs::write(&path, bytes).unwrap();
    let mut host = reopen_rewind(config, &transport, now).unwrap();
    host.resume_recovered(handles[0]).unwrap();
    for _ in 0..3 {
        run_round(&mut host, "go", &mut now);
    }
    let lengths: Vec<_> = transport.requests().iter().map(|r| r.input.len()).collect();
    assert_eq!(
        lengths,
        [1, 2, 3, 2],
        "a legacy cycle starts at its saved prefix"
    );
    drop(host);
    std::fs::remove_dir_all(dir).unwrap();
}
