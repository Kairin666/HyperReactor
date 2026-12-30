//! Vision/OCR Program candidate publishing (`CandidateOrigin::VisionProgram`):
//! verifies authority (`VIEW`), coordinate scaling (`Physical` <-> `Css`),
//! capture freshness, scene epoch binding, declared capture ROI containment,
//! and snapshot withdrawal on scene move or `VIEW` revocation.

use hyperreactor_kernel::{
    Handle, Rights, Ring,
    adapter::{self, DeviceMessage, Event as AdapterEvent, EventKind as AdapterEventKind},
    contract::{
        TriggerConfig,
        config::{
            ExternalSpec, FeedSpec, FeedWindow, LatestWindow, ProgramRef, RenewMode,
            SourceKind, TargetKind,
        },
    },
    entries::Access,
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        program::{
            Body, EntrySpec, ProgramCtx, ProgramError, ProgramRegistry, ProgramSpec,
            VisionCandidate, VisionObservation, VisionSpace,
            tools::CandidateOrigin,
        },
        testing::{RecordingDevice, scene},
    },
    media::frame::StoredFrame,
    obs::EventKind,
    programs::{Limits, Policy},
    roi::Roi,
    triggers::Event,
};
use serde_json::json;
use std::sync::{Arc, Mutex};

const NOW: u64 = 2_000_000;

fn frame_at(width: u32, height: u32, captured_us: u64, scene_epoch: u64) -> StoredFrame {
    StoredFrame {
        id: 1,
        width,
        height,
        pixels: vec![0x40; width as usize * height as usize * 4],
        encoded: false,
        captured_us,
        sequence: 1,
        scene: scene_epoch,
        geometry: Roi::new(0, 0, width, height).unwrap(),
    }
}

fn setup_host(
    dpr: f64,
    candidates_enabled: bool,
    program_fn: Arc<dyn Fn(&mut ProgramCtx) -> Result<(), String> + Send + Sync>,
) -> (Host, Arc<ManualClock>, Arc<RecordingDevice>) {
    let mut registry = ProgramRegistry::new();
    registry.install(
        ProgramSpec::new(
            77,
            Limits {
                concurrency: 2.try_into().unwrap(),
                pending_per_trigger: 4.try_into().unwrap(),
                default: Policy::Ordered,
                rights: Rights::ALL,
            },
        )
        .entry(EntrySpec {
            name: "detect".to_owned(),
            access: Access::Concurrent(1.try_into().unwrap()),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(program_fn),
        }),
    );
    let mut scene_info = scene("https://example.com/app", 1, 3);
    scene_info.viewport = adapter::Viewport {
        w: 640,
        h: 480,
        dpr,
    };
    let device = Arc::new(RecordingDevice::new(scene_info));
    let mut config = HostConfig::default();
    config.tools.enabled = true;
    config.tools.candidates.enabled = candidates_enabled;
    config.tools.vision.enabled = false;
    config.concurrency.slots = 16;
    let mut deps = HostDeps::new(device.clone());
    deps.programs = registry;
    let clock = Arc::new(ManualClock::new(NOW));
    deps.clock = clock.clone();
    let host = Host::new(config, deps);
    (host, clock, device)
}

fn register_detector(
    host: &mut Host,
    rights: Rights,
    feeds: Vec<FeedSpec>,
) -> Handle {
    let mut trigger = TriggerConfig::default();
    trigger.source.kind = SourceKind::External;
    trigger.source.external = Some(ExternalSpec {
        channel: "detect".to_owned(),
    });
    trigger.target.kind = TargetKind::Program;
    trigger.target.program = Some(ProgramRef {
        id: 77,
        version: None,
        function: "detect".to_owned(),
    });
    trigger.target.policy = hyperreactor_kernel::contract::config::Policy::Ordered;
    trigger.lifecycle.renew_mode = RenewMode::Auto;
    trigger.limits.expires_at_us = Some(u64::MAX / 2);
    trigger.capture.feeds = feeds;
    host.register(0, Ring::Reactor, rights, Arc::new(trigger), NOW)
        .expect("detector trigger registers")
}

fn drive_until<T>(
    host: &mut Host,
    clock: &ManualClock,
    done: &Mutex<Option<T>>,
) -> T {
    for _ in 0..400 {
        let now = clock.advance(1_000);
        host.step(now);
        if let Some(value) = done.lock().unwrap().take() {
            return value;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    panic!("program round did not finish in time");
}

#[test]
fn vision_program_publishes_physical_candidates_with_adapter_dom_disabled() {
    let outcome = Arc::new(Mutex::new(None));
    let log = outcome.clone();
    let (mut host, clock, device) = setup_host(
        2.0,
        false,
        Arc::new(move |ctx: &mut ProgramCtx| {
            let frame = ctx.latest_frame().expect("VIEW reads latest frame");
            let box_roi = Roi::new(200, 100, 60, 40).unwrap();
            let cand = VisionCandidate::from_roi(42, "button", "submit", box_roi, false).unwrap();
            let res = ctx.publish_candidates(VisionObservation::for_frame(
                &frame,
                VisionSpace::Physical,
                vec![cand],
            ));
            *log.lock().unwrap() = Some(res);
            ctx.reply(json!({"ok": true}));
            Ok(())
        }),
    );

    // Populate SceneState first, then publish frame matching epoch 1 @ 1280x960 (2.0 DPR of 640x480).
    let now = clock.advance(1_000);
    host.step(now);
    host.frames()
        .publish(Arc::new(frame_at(1280, 960, clock.now(), 1)));

    let handle = register_detector(&mut host, Rights::VIEW | Rights::RUN | Rights::RENEW | Rights::FIRE | Rights::COMMIT, Vec::new());
    host.deliver(
        Event::ExternalChannel {
            channel: "detect".to_owned(),
        },
        clock.advance(1_000),
    );
    let version = drive_until(&mut host, &clock, &outcome)
        .expect("vision program should publish candidates cleanly");
    assert_eq!(version, 1);

    let snapshot = host.tools().candidates().expect("candidate snapshot must be present");
    assert_eq!(snapshot.origin, CandidateOrigin::VisionProgram);
    assert_eq!(snapshot.issuer, Some(handle));
    assert_eq!(snapshot.required, Rights::VIEW);
    assert_eq!(snapshot.scene.epoch, 1);
    assert_eq!(snapshot.items.len(), 1);
    assert_eq!(snapshot.items[0].object_id, 42);
    assert_eq!((snapshot.items[0].x, snapshot.items[0].y, snapshot.items[0].w, snapshot.items[0].h), (100, 50, 30, 20));
    assert_eq!(snapshot.members[0].bounds, Roi::new(200, 100, 60, 40).unwrap());
    assert_eq!(host.candidate_stats().published, 1);
    assert!(
        host.bus().snapshot(0).iter().any(|e| {
            e.kind == EventKind::Other("candidate.published".to_owned())
                && e.data["origin"] == json!("vision_program")
                && e.data["count"] == json!(1)
        }),
        "candidate.published event must record origin=vision_program"
    );

    // Revoking VIEW on the issuer withdraws its VisionProgram snapshot on next step,
    // even though AdapterDom polling is disabled.
    assert!(host.kernel_mut().revoke(None, handle, Rights::VIEW, |_, _, _| true));
    host.step(clock.advance(1_000));
    assert!(
        host.tools().candidates().is_none(),
        "revoking issuer VIEW must withdraw VisionProgram candidate snapshot"
    );
    let _ = device;
}

#[test]
fn vision_program_scene_change_withdraws_snapshot() {
    let outcome = Arc::new(Mutex::new(None));
    let log = outcome.clone();
    let (mut host, clock, device) = setup_host(
        1.0,
        false,
        Arc::new(move |ctx: &mut ProgramCtx| {
            let obs = VisionObservation {
                captured_us: NOW + 500,
                scene: 1,
                roi: None,
                space: VisionSpace::Css,
                items: vec![VisionCandidate {
                    object_id: 9,
                    kind: "link".to_owned(),
                    label: "docs".to_owned(),
                    x: 10,
                    y: 20,
                    w: 50,
                    h: 24,
                    selected: false,
                }],
            };
            *log.lock().unwrap() = Some(ctx.publish_candidates(obs));
            ctx.reply(json!({"ok": true}));
            Ok(())
        }),
    );

    host.step(clock.advance(1_000));
    let _handle = register_detector(&mut host, Rights::VIEW | Rights::RUN | Rights::RENEW | Rights::FIRE | Rights::COMMIT, Vec::new());
    host.deliver(
        Event::ExternalChannel {
            channel: "detect".to_owned(),
        },
        clock.advance(1_000),
    );
    let result = drive_until(&mut host, &clock, &outcome);
    assert!(result.is_ok(), "CSS observation should publish: {result:?}");
    assert!(host.tools().candidates().is_some());

    // Advance epoch on device -> host must withdraw VisionProgram candidates once scene moves.
    let mut moved = scene("https://example.com/next", 2, 1);
    moved.viewport = adapter::Viewport { w: 640, h: 480, dpr: 1.0 };
    device.set_scene(moved);
    device.push(DeviceMessage::Event(AdapterEvent {
        kind: AdapterEventKind::Scene,
        epoch: Some(2),
        revision: Some(1),
        data: json!({
            "type": "event",
            "kind": "scene",
            "epoch": 2,
            "revision": 1,
            "url": "https://example.com/next",
            "title": "Next",
            "foreground": true,
            "visible": true,
            "viewport": {"w": 640, "h": 480, "dpr": 1.0}
        }),
    }));
    for _ in 0..400 {
        host.step(clock.advance(2_000));
        if host.scene().epoch == 2 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(host.scene().epoch, 2);
    assert!(
        host.tools().candidates().is_none(),
        "scene epoch change must invalidate VisionProgram candidate snapshot"
    );
}

#[test]
fn vision_program_refuses_without_view_or_wrong_epoch_or_outside_roi_or_stale_capture() {
    let cases = Arc::new(Mutex::new(Vec::new()));
    let log = cases.clone();
    let (mut host, clock, _device) = setup_host(
        1.0,
        false,
        Arc::new(move |ctx: &mut ProgramCtx| {
            let now_base = NOW + 1_000;
            // 1. Future capture
            let future = ctx.publish_candidates(VisionObservation {
                captured_us: now_base + 50_000_000,
                scene: 1,
                roi: None,
                space: VisionSpace::Css,
                items: Vec::new(),
            });
            // 2. Wrong epoch
            let wrong_epoch = ctx.publish_candidates(VisionObservation {
                captured_us: now_base,
                scene: 99,
                roi: None,
                space: VisionSpace::Css,
                items: Vec::new(),
            });
            // 3. Stale capture (> latest.max_age_ms = 50ms)
            let stale = ctx.publish_candidates(VisionObservation {
                captured_us: 10,
                scene: 1,
                roi: None,
                space: VisionSpace::Css,
                items: Vec::new(),
            });
            // 4. Candidate outside declared ROI [0, 0, 100, 100]
            let outside_roi = ctx.publish_candidates(VisionObservation {
                captured_us: now_base,
                scene: 1,
                roi: Some(Roi::new(0, 0, 100, 100).unwrap()),
                space: VisionSpace::Physical,
                items: vec![VisionCandidate::from_roi(1, "btn", "x", Roi::new(150, 150, 20, 20).unwrap(), false).unwrap()],
            });
            log.lock().unwrap().push((future, wrong_epoch, stale, outside_roi));
            ctx.reply(json!({"ok": true}));
            Ok(())
        }),
    );

    host.step(clock.advance(1_000));
    let bounded_feed = FeedSpec {
        id: 1,
        roi: Some(hyperreactor_kernel::contract::config::Roi {
            x: 0,
            y: 0,
            w: 100,
            h: 100,
        }),
        window: FeedWindow {
            latest: Some(LatestWindow {
                count: 1,
                max_age_ms: 50,
            }),
            ..FeedWindow::default()
        },
        ..FeedSpec::default()
    };
    let _handle = register_detector(
        &mut host,
        Rights::VIEW | Rights::RUN | Rights::RENEW | Rights::FIRE | Rights::COMMIT,
        vec![bounded_feed.clone()],
    );
    host.deliver(
        Event::ExternalChannel {
            channel: "detect".to_owned(),
        },
        clock.advance(1_000),
    );
    for _ in 0..400 {
        let now = clock.advance(1_000);
        host.step(now);
        if !cases.lock().unwrap().is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let guard = cases.lock().unwrap();
    let (future, wrong_epoch, stale, outside_roi) = &guard[0];
    assert!(matches!(future, Err(ProgramError::Refused(_))), "future capture must refuse: {future:?}");
    assert!(matches!(wrong_epoch, Err(ProgramError::Refused(_))), "wrong epoch must refuse: {wrong_epoch:?}");
    assert!(matches!(stale, Err(ProgramError::Refused(_))), "stale capture must refuse: {stale:?}");
    assert!(matches!(outside_roi, Err(ProgramError::Refused(_))), "outside declared ROI must refuse: {outside_roi:?}");
    assert!(host.tools().candidates().is_none(), "refused publishes must leave snapshot empty");

    // Now test missing VIEW right altogether.
    drop(guard);
    let no_view_res = Arc::new(Mutex::new(None));
    let no_view_log = no_view_res.clone();
    let (mut host2, clock2, _dev2) = setup_host(
        1.0,
        false,
        Arc::new(move |ctx: &mut ProgramCtx| {
            let res = ctx.publish_candidates(VisionObservation {
                captured_us: NOW,
                scene: 1,
                roi: None,
                space: VisionSpace::Css,
                items: Vec::new(),
            });
            *no_view_log.lock().unwrap() = Some(res);
            ctx.reply(json!({"ok": true}));
            Ok(())
        }),
    );
    host2.step(clock2.advance(1_000));
    let _h2 = register_detector(&mut host2, Rights::RUN | Rights::RENEW | Rights::FIRE | Rights::COMMIT, Vec::new());
    host2.deliver(Event::ExternalChannel { channel: "detect".to_owned() }, clock2.advance(1_000));
    let res = drive_until(&mut host2, &clock2, &no_view_res);
    assert!(matches!(res, Err(ProgramError::Refused(_))), "missing VIEW must refuse: {res:?}");
}
