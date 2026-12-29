//! P09-9B dev-scale regression guards for the host latency optimisations.
//!
//! These deliberately use small sample counts and assert behaviour (requests,
//! blocks, round completion) rather than machine-dependent microsecond
//! thresholds. Full Release raw measurements live under
//! `the development benchmark artifacts`.
use hyperreactor_kernel::host::testing::perf::{self, Options};

#[test]
fn a_rejected_act_does_not_lend_its_poll_time_to_the_next_round() {
    use hyperreactor_kernel::{
        Rights, Ring,
        host::{
            Host, HostDeps,
            config::HostConfig,
            testing::{ActScript, RecordingDevice, scene},
        },
        triggers::Event,
    };
    use std::{sync::Arc, time::Duration};

    let clock = perf::Probe::new(true);
    let device = Arc::new(RecordingDevice::new(scene("https://example.invalid/", 1, 1)));
    device.script([ActScript::rejected("busy"), ActScript::applied()]);
    let device = Arc::new(perf::TimedDevice::wrap(clock.clone(), device));
    let mut deps = HostDeps::new(device.clone());
    deps.clock = Arc::new(perf::ProbeClock(clock.clone()));
    deps.programs = perf::chatter_registry(1);
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    config.security.policy = perf::open_policy();
    let mut host = Host::new(config, deps);
    let limit = Duration::from_secs(5);
    assert!(perf::drive_until(&mut host, &clock, limit, |h| h.scene().observed));
    let trigger = perf::external_program(perf::EFFECT_PROGRAM, "effect", "click", Some(2));
    host.register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), clock.now_us()).unwrap();
    for _ in 0..2 {
        let input = Event::ExternalChannel { channel: "click".into() };
        assert_eq!(host.deliver(input, clock.now_us()), 1);
        assert!(perf::drive_until(&mut host, &clock, limit, |h| {
            h.rounds().is_empty() && !h.programs_busy() && h.bridge().outstanding() == 0
        }));
    }
    let sends = device.act_sends();
    let polls = device.act_acks();
    assert_eq!((sends.len(), polls.len()), (2, 2));
    let events = host.bus().snapshot(0);
    for analysis in [
        device.analyze(&events, &[], &[]),
        perf::analyze(&events, &[], &[], &sends, &polls),
    ] {
        assert_eq!((analysis.completion.dispatched, analysis.completion.applied), (2, 1));
        let traces = &analysis.rounds;
        assert_eq!(traces.len(), 2);
        assert_eq!(traces[0].rejected.as_deref(), Some("busy"));
        assert_eq!(traces[1].ack_poll_us, Some(polls[1]), "successful act must use its own receipt");
        assert_eq!(traces[0].ack_poll_us, Some(polls[0]));
    }
    host.shutdown();
}

#[test]
fn ticketed_polls_survive_out_of_order_replies_and_a_partial_bus_snapshot() {
    use hyperreactor_kernel::{
        adapter::{ActOp, ActRequest, Device, DeviceRequest, Ticket},
        host::testing::{ActScript, RecordingDevice},
        obs::{EventKind, ObsEvent},
    };
    use std::sync::Arc;

    let fake = Arc::new(RecordingDevice::default());
    fake.hold_acts(true);
    let device = perf::TimedDevice::wrap(perf::Probe::new(true), fake.clone());
    let send = || device.send(DeviceRequest::Act(ActRequest::new(ActOp::Move, 1)), 0);
    let first = send();
    let second = send();
    let dispatch = |round, ticket: Ticket| {
        ObsEvent::new(0, EventKind::EffectDispatched)
            .with_round(round)
            .with_data(serde_json::json!({"ticket":ticket.get()}))
    };
    let events = [dispatch(1, first), dispatch(2, second)];
    assert!(fake.answer_held(second, ActScript::applied()));
    assert_eq!(device.poll().len(), 1);
    let watcher = device.acks();
    let partial = device.analyze(&events, &[], &[]);
    assert_eq!(partial.rounds[0].ack_poll_us, None);
    assert_eq!(partial.rounds[1].ack_poll_us, Some(device.act_acks()[0]));
    assert_eq!(partial.completion.applied, 0, "polling does not settle an effect");

    assert!(fake.answer_held(first, ActScript::uncertain("late")));
    assert_eq!(device.poll().len(), 1);
    let polls = device.act_acks();
    assert_eq!(*watcher.lock().unwrap(), polls);
    let both = device.analyze(&events, &[], &[]);
    assert_eq!(both.rounds[0].ack_poll_us, Some(polls[1]));
    assert_eq!(both.rounds[1].ack_poll_us, Some(polls[0]));
    // An evicted dispatch must not move the earlier send to round two.
    let clipped = device.analyze(&events[1..], &[], &[]);
    assert_eq!(clipped.rounds[0].ticket, Some(second.get()));
    assert_eq!(clipped.rounds[0].ack_poll_us, Some(polls[0]));
    // A later successful action cannot overwrite the first action's timing.
    let together = device.analyze(&[
        dispatch(1, first),
        dispatch(1, second),
        ObsEvent::new(polls[0], EventKind::EffectApplied)
            .with_round(1)
            .with_data(serde_json::json!({"ticket":second.get()})),
    ], &[], &[]);
    assert_eq!(together.completion.applied, 1);
    assert_eq!(together.rounds[0].ticket, Some(first.get()));
    assert_eq!(together.rounds[0].ack_poll_us, Some(polls[1]));
    assert_eq!(together.rounds[0].applied_us, None);
    let old = perf::analyze(&events, &[], &[], &device.act_sends(), &polls);
    assert!(old.rounds.iter().all(|r| r.ack_poll_us.is_none()), "no guess from bare timestamps");
}

#[test]
fn clipped_round_cannot_reuse_an_earlier_tickets_application_time() {
    use hyperreactor_kernel::obs::{EventKind, ObsEvent};

    let send = |ticket, at_us| perf::SendLog {
        ticket, at_us, now_us: at_us, kind: "act", op: None, point: None,
    };
    let sends = [send(1, 10), send(2, 30)];
    let event = |at, kind, ticket: u64| ObsEvent::new(at, kind)
        .with_round(1)
        .with_data(serde_json::json!({"ticket": ticket}));
    let events = [
        event(10, EventKind::EffectDispatched, 1),
        event(20, EventKind::EffectApplied, 1),
        event(30, EventKind::EffectDispatched, 2),
        event(40, EventKind::EffectApplied, 2),
    ];
    let analyze = |events: &[ObsEvent], polls: &[u64]| {
        perf::analyze(events, &[], &[], &sends, polls).rounds.remove(0)
    };
    assert_eq!(analyze(&events, &[19, 39]).applied_us, Some(20));
    let clipped = analyze(&events[1..], &[19, 39]);
    assert_eq!((clipped.ticket, clipped.send_us, clipped.ack_poll_us), (Some(2), Some(30), Some(39)));
    assert_eq!(clipped.applied_us, Some(40));
    assert_eq!(analyze(&events[1..3], &[19]).applied_us, None);
    let legacy = ObsEvent::new(20, EventKind::EffectApplied).with_round(1);
    assert_eq!(analyze(&[legacy], &[]).applied_us, Some(20));
}

#[test]
fn m3_prepared_image_suffix_is_complete_after_assembly_copy_reduction() {
    let mut opts = Options::smoke();
    opts.load = false;
    let section = perf::m3(&opts, 4);
    assert_eq!(section.rows.len(), 3, "text, one image and eight images are all measured");
    // The benchmark Host registers edit and sql only with its SQLite archive.
    // The image count must not change the available tools in either build.
    let tools = if cfg!(feature = "sqlite") { "工具 11 个" } else { "工具 9 个" };
    for row in &section.rows {
        assert_eq!(row.stats.count, 4, "each M3 arm returns every requested sample: {}", row.metric);
        assert!(row.samples.iter().all(|value| *value > 0), "every request reached the transport: {}", row.metric);
        assert!(row.note.contains(tools), "expected {tools} after suffix materialisation: {}", row.note);
    }
    let eight = &section.rows[2];
    assert!(eight.metric.contains("8 张图"), "third arm is the eight-image request");
    assert!(eight.note.contains("图片 8 张"), "all eight prepared images survive assembly: {}", eight.note);
    assert_eq!(section.completions.len(), 3);
    for completion in &section.completions {
        assert_eq!(completion.started, 4, "{} starts every round", completion.scenario);
        assert_eq!(completion.requests, 4, "{} sends every request", completion.scenario);
        assert_eq!(completion.aborted, 0, "every M3 round completes normally: {}", completion.scenario);
    }
}

#[test]
fn m1_hybrid_wait_delivers_periodic_rounds_and_honours_stop() {
    let mut opts = Options::smoke();
    opts.load = false;
    let section = perf::m1(&opts, 12);
    assert!(section.rows.len() >= 2, "real-loop, no-wait and step-cost rows are reported");
    let real = &section.rows[0];
    assert!(real.metric.starts_with("M1 到期"), "first row is the real run-loop wake latency");
    assert!(real.stats.count >= 8, "hybrid wait must not lose or skip most 20ms periodic rounds: {} / 12", real.stats.count);
    assert!(section.rows.iter().any(|row| row.metric.contains("step() 自身耗时")), "step cost arm exists");
    assert!(section.completions.iter().all(|completion| completion.started > 0), "run loop and no-wait arm both start rounds");
}
