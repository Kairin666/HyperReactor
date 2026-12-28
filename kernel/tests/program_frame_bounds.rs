//! P0-1: every ProgramCtx latest-frame entry (`latest_frame`, `frame_roi`,
//! `pin_frame` and delegated-frame reads/relays) obeys the same age, scene
//! and evidence-deadline rules as `change_frame`. These tests are targeted at
//! that gate; they do not start a browser, provider or GPU workload.

use hyperreactor_kernel::{
    Handle, Rights, Ring,
    adapter::{self, Caps, Device, DeviceMessage, DeviceRequest, ResponseBody, Ticket},
    contract::{
        TriggerConfig,
        config::{
            ExternalSpec, FeedSpec, FeedWindow, LatestWindow, Policy as QueuePolicy, ProgramRef,
            RenewMode, SignalSpec, SourceKind, TargetKind,
        },
    },
    entries::Access,
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        program::{Body, EntrySpec, ProgramCtx, ProgramFn, ProgramRegistry, ProgramSpec},
        testing::{RecordingDevice, SyntheticFrames, perf::open_policy, scene},
    },
    media::frame::StoredFrame,
    obs::EventKind,
    programs::{Limits, Policy},
    roi::{Roi, RoiPlan},
    tools::Action,
    triggers::Event,
};
use serde_json::json;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

const NOW: u64 = 10_000_000;
const MS: u64 = 1_000;
const PROGRAM: u64 = 41;
const WAIT_LIMIT: Duration = Duration::from_secs(20);

fn limits() -> Limits {
    Limits {
        concurrency: 4.try_into().unwrap(),
        pending_per_trigger: 8.try_into().unwrap(),
        default: Policy::Ordered,
        rights: Rights::ALL,
    }
}

fn base_config() -> HostConfig {
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    config.concurrency.slots = 16;
    config.security.policy = open_policy();
    config
}

fn registry(
    body: impl Fn(&mut ProgramCtx) -> Result<(), String> + Send + Sync + 'static,
) -> ProgramRegistry {
    let mut registry = ProgramRegistry::new();
    registry.install(ProgramSpec::new(PROGRAM, limits()).entry(EntrySpec {
        name: "run".to_owned(),
        access: Access::Concurrent(1.try_into().unwrap()),
        default: Policy::Ordered,
        rights: Rights::ALL,
        body: Body::Thread(Arc::new(body)),
    }));
    registry
}

fn latest_feed(max_age_ms: u64) -> FeedSpec {
    FeedSpec {
        id: 5,
        window: FeedWindow {
            latest: Some(LatestWindow {
                count: 1,
                max_age_ms,
            }),
            ..FeedWindow::default()
        },
        ..FeedSpec::default()
    }
}

fn signal(name: &str) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Signal;
    config.source.signal = Some(SignalSpec {
        name: name.to_owned(),
    });
    config.limits.expires_at_us = Some(u64::MAX / 2);
    config
}

fn callable_signal() -> TriggerConfig {
    signal("*")
}

fn external(channel: &str) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec {
        channel: channel.to_owned(),
    });
    config.limits.expires_at_us = Some(u64::MAX / 2);
    config
}

fn to_function(mut config: TriggerConfig, id: u64, function: &str) -> TriggerConfig {
    config.target.kind = TargetKind::Program;
    config.target.program = Some(ProgramRef {
        id,
        version: None,
        function: function.to_owned(),
    });
    config.target.policy = QueuePolicy::Ordered;
    config.limits.budget.rpm_class = hyperreactor_kernel::contract::config::RpmClass::Shared;
    config.lifecycle.renew_mode = RenewMode::Auto;
    config
}

fn full_roi() -> Roi {
    Roi::new(0, 0, 32, 32).unwrap()
}

fn frame(sequence: u64, scene_epoch: u64, captured_us: u64) -> StoredFrame {
    StoredFrame {
        id: sequence,
        width: 32,
        height: 32,
        pixels: vec![sequence as u8; 32 * 32 * 4],
        encoded: false,
        captured_us,
        sequence,
        scene: scene_epoch,
        geometry: full_roi(),
    }
}

fn wait_for_scene(host: &mut Host, clock: &ManualClock) {
    let wall = Instant::now() + WAIT_LIMIT;
    while !host.scene().observed {
        assert!(Instant::now() < wall, "the host did not observe the scene");
        host.step(clock.now());
        std::thread::sleep(Duration::from_millis(1));
    }
}

struct Fixture {
    host: Host,
    clock: Arc<ManualClock>,
    device: Arc<RecordingDevice>,
}

impl Fixture {
    fn new(body: impl Fn(&mut ProgramCtx) -> Result<(), String> + Send + Sync + 'static) -> Self {
        Self::with_programs(registry(body))
    }

    fn with_programs(programs: ProgramRegistry) -> Self {
        let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
        let clock = Arc::new(ManualClock::new(NOW));
        let mut deps = HostDeps::new(device.clone());
        deps.programs = programs;
        deps.clock = clock.clone();
        let mut host = Host::new(base_config(), deps);
        wait_for_scene(&mut host, &clock);
        Self {
            host,
            clock,
            device,
        }
    }

    fn register(&mut self, channel: &str, feeds: Vec<FeedSpec>) -> Handle {
        let mut config = to_function(external(channel), PROGRAM, "run");
        config.capture.feeds = feeds;
        self.host
            .register(
                0,
                Ring::Reactor,
                Rights::ALL,
                Arc::new(config),
                self.clock.now(),
            )
            .expect("the probe trigger registers")
    }
}

fn start_probe(fx: &mut Fixture, channel: &str) {
    assert_eq!(
        fx.host.deliver(
            Event::ExternalChannel {
                channel: channel.to_owned()
            },
            fx.clock.now(),
        ),
        1,
        "the external probe event is admitted"
    );
}

fn program_spec(id: u64, body: Body) -> ProgramSpec {
    ProgramSpec::new(id, limits()).entry(EntrySpec {
        name: "run".to_owned(),
        access: Access::Concurrent(1.try_into().unwrap()),
        default: Policy::Ordered,
        rights: Rights::ALL,
        body,
    })
}

#[test]
fn stale_latest_frames_are_refused_for_latest_crop_and_pin() {
    // Feed-declared age (400 ms) and the documented contract default (1000 ms)
    // both refuse an old published frame through every ProgramCtx entry.
    for (feeds, age_us) in [(vec![latest_feed(400)], 500 * MS), (Vec::new(), 1_100 * MS)] {
        let probes: Arc<Mutex<Vec<(bool, bool, bool)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen = probes.clone();
        let mut fx = Fixture::new(move |ctx| {
            let latest = ctx.latest_frame().is_some();
            let crop = ctx.frame_roi(Roi::new(0, 0, 16, 16).unwrap()).is_some();
            let pin = ctx
                .pin_frame(Some(Roi::new(0, 0, 16, 16).unwrap()))
                .is_some();
            if latest || crop || pin {
                // A stale read must never become a reason to submit an action.
                let _ = ctx.act(Action::Click { x: 8, y: 8 });
            }
            seen.lock().unwrap().push((latest, crop, pin));
            ctx.reply(json!({"stale": true}));
            Ok(())
        });
        let source = fx.register("go", feeds.clone());
        let old = Arc::new(frame(3, 1, NOW - age_us));
        start_probe(&mut fx, "go");
        let wall = Instant::now() + WAIT_LIMIT;
        while probes.lock().unwrap().is_empty() {
            assert!(Instant::now() < wall, "the stale probe did not run");
            // The synthetic device has its own pre-roll. Keep this known stale
            // frame latest at the host step that serves the program request.
            fx.host.frames().publish(old.clone());
            let now = fx.clock.advance(100);
            fx.host.step(now);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            probes.lock().unwrap()[0],
            (false, false, false),
            "feeds={feeds:?} age_us={age_us}"
        );
        let events = fx.host.bus().snapshot(0);
        let queued = events
            .iter()
            .filter(|event| event.kind == EventKind::EffectQueued && event.trigger == Some(source))
            .count();
        assert_eq!(queued, 0, "a stale read must queue no effect");
        assert!(
            fx.device.acts().is_empty(),
            "a stale read must dispatch no action"
        );
        fx.host.shutdown();
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn fresh_latest_read_dispatches_with_only_the_remaining_ttl() {
    let gate = Arc::new(AtomicBool::new(false));
    let read_done = Arc::new(AtomicBool::new(false));
    let outcomes: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let (body_gate, body_read, body_outcomes) = (gate.clone(), read_done.clone(), outcomes.clone());
    let mut fx = Fixture::new(move |ctx| {
        let frame = ctx
            .latest_frame()
            .ok_or("the fresh latest frame must be readable")?;
        if frame.sequence != 7 {
            return Err(format!("unexpected frame sequence {}", frame.sequence));
        }
        let crop = ctx
            .frame_roi(Roi::new(0, 0, 8, 8).unwrap())
            .ok_or("a crop inside the declared region must be readable")?;
        if crop.captured_us != frame.captured_us {
            return Err("the crop lost its capture time".to_owned());
        }
        body_read.store(true, Ordering::SeqCst);
        while !body_gate.load(Ordering::SeqCst) && !ctx.cancelled() {
            std::thread::sleep(Duration::from_millis(1));
        }
        if ctx.cancelled() {
            return Ok(());
        }
        let outcome = match ctx.act(Action::Click { x: 8, y: 8 }) {
            Ok(status) => format!("{status:?}"),
            Err(error) => format!("{error:?}"),
        };
        body_outcomes.lock().unwrap().push(outcome);
        Ok(())
    });
    let source = fx.register("go", vec![latest_feed(400)]);
    let fresh = Arc::new(frame(7, 1, NOW));
    fx.host
        .frames()
        .publish_in_scene(fresh.clone(), fx.host.scene().generation);
    start_probe(&mut fx, "go");
    let wall = Instant::now() + WAIT_LIMIT;
    while !read_done.load(Ordering::SeqCst) {
        assert!(
            Instant::now() < wall,
            "the fresh probe did not read a frame"
        );
        fx.host
            .frames()
            .publish_in_scene(fresh.clone(), fx.host.scene().generation);
        let now = fx.clock.advance(100);
        fx.host.step(now);
        std::thread::sleep(Duration::from_millis(1));
    }
    let round = fx
        .host
        .rounds()
        .iter()
        .find(|round| round.source == source)
        .expect("the probe round stays in flight while its gate is closed");
    assert_eq!(round.evidence_us, Some(NOW));
    assert_eq!(round.evidence_deadline_us, Some(NOW + 400 * MS));
    assert_eq!(round.action_deadline_us(), Some(NOW + 400 * MS));
    let release = NOW + 150 * MS;
    fx.clock.set(release);
    gate.store(true, Ordering::SeqCst);
    let wall = Instant::now() + WAIT_LIMIT;
    while outcomes.lock().unwrap().is_empty() {
        assert!(Instant::now() < wall, "the fresh click did not settle");
        fx.host.step(release);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(outcomes.lock().unwrap()[0], "Success");
    let acts = fx.device.acts();
    assert_eq!(acts.len(), 1, "one authorized click reached the device");
    assert_eq!(
        acts[0].ttl_ms,
        Some(250),
        "the adapter receives only the remaining evidence TTL"
    );
    fx.host.shutdown();
}

#[test]
fn a_repeat_fresh_read_cannot_refresh_the_original_evidence_deadline() {
    let gate = Arc::new(AtomicBool::new(false));
    let first_read = Arc::new(AtomicBool::new(false));
    let outcomes: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let (body_gate, body_first, body_outcomes) =
        (gate.clone(), first_read.clone(), outcomes.clone());
    let mut fx = Fixture::new(move |ctx| {
        let first = ctx
            .latest_frame()
            .ok_or("the first fresh frame must be readable")?;
        let first_at = first.captured_us;
        body_first.store(true, Ordering::SeqCst);
        while !body_gate.load(Ordering::SeqCst) && !ctx.cancelled() {
            std::thread::sleep(Duration::from_millis(1));
        }
        if ctx.cancelled() {
            return Ok(());
        }
        let second = ctx
            .latest_frame()
            .ok_or("the repeat fresh frame must be readable")?;
        if second.captured_us <= first_at {
            return Err("the repeat read did not receive the newer capture".to_owned());
        }
        let outcome = match ctx.act(Action::Click { x: 8, y: 8 }) {
            Ok(status) => format!("{status:?}"),
            Err(error) => format!("{error:?}"),
        };
        body_outcomes.lock().unwrap().push(outcome);
        Ok(())
    });
    let source = fx.register("go", vec![latest_feed(400)]);
    let first = Arc::new(frame(1, 1, NOW));
    fx.host
        .frames()
        .publish_in_scene(first.clone(), fx.host.scene().generation);
    start_probe(&mut fx, "go");
    let wall = Instant::now() + WAIT_LIMIT;
    while !first_read.load(Ordering::SeqCst) {
        assert!(Instant::now() < wall, "the first fresh probe did not read");
        fx.host
            .frames()
            .publish_in_scene(first.clone(), fx.host.scene().generation);
        let now = fx.clock.advance(100);
        fx.host.step(now);
        std::thread::sleep(Duration::from_millis(1));
    }
    let round = fx
        .host
        .rounds()
        .iter()
        .find(|round| round.source == source)
        .expect("the probe round stays in flight while its gate is closed");
    assert_eq!(round.evidence_us, Some(NOW));
    assert_eq!(round.evidence_deadline_us, Some(NOW + 400 * MS));
    assert_eq!(round.action_deadline_us(), Some(NOW + 400 * MS));
    let release = NOW + 400 * MS;
    let second = Arc::new(frame(2, 1, release));
    fx.host
        .frames()
        .publish_in_scene(second.clone(), fx.host.scene().generation);
    fx.clock.set(release);
    gate.store(true, Ordering::SeqCst);
    let wall = Instant::now() + WAIT_LIMIT;
    while outcomes.lock().unwrap().is_empty() {
        assert!(
            Instant::now() < wall,
            "the repeat read and action did not settle"
        );
        fx.host.step(release);
        std::thread::sleep(Duration::from_millis(1));
    }
    let outcome = outcomes.lock().unwrap()[0].clone();
    assert!(
        outcome.contains("Stale"),
        "the old deadline must still gate the new action: {outcome}"
    );
    assert!(
        fx.device.acts().is_empty(),
        "a Stale action must not reach the device"
    );
    fx.host.shutdown();
}

#[test]
fn scene_generation_change_refuses_the_old_latest_frame() {
    for case in ["url", "epoch"] {
        let seen: Arc<Mutex<Vec<(bool, bool, Option<u64>)>>> = Arc::new(Mutex::new(Vec::new()));
        let first_read = Arc::new(AtomicBool::new(false));
        let gate = Arc::new(AtomicBool::new(false));
        let (body_seen, body_first, body_gate) = (seen.clone(), first_read.clone(), gate.clone());
        let mut fx = Fixture::new(move |ctx| {
            let first = ctx.latest_frame();
            if let Some(frame) = &first {
                if frame.scene != 1 {
                    return Err(format!("unexpected first epoch {}", frame.scene));
                }
            }
            body_first.store(first.is_some(), Ordering::SeqCst);
            while !body_gate.load(Ordering::SeqCst) && !ctx.cancelled() {
                std::thread::sleep(Duration::from_millis(1));
            }
            if ctx.cancelled() {
                return Ok(());
            }
            let second = ctx.latest_frame();
            body_seen.lock().unwrap().push((
                first.is_some(),
                second.is_some(),
                second.map(|frame| frame.scene),
            ));
            ctx.reply(json!({"case": case}));
            Ok(())
        });
        let _source = fx.register("go", Vec::new());
        let old_gen = fx.host.scene().generation;
        let old = Arc::new(frame(5, 1, NOW));
        fx.host.frames().publish_in_scene(old.clone(), old_gen);
        start_probe(&mut fx, "go");
        let wall = Instant::now() + WAIT_LIMIT;
        while !first_read.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < wall,
                "the scene probe did not read its first frame"
            );
            fx.host.frames().publish_in_scene(old.clone(), old_gen);
            let now = fx.clock.advance(100);
            fx.host.step(now);
            std::thread::sleep(Duration::from_millis(1));
        }
        let next_epoch = if case == "epoch" { 2 } else { 1 };
        fx.device.push(DeviceMessage::Event(adapter::Event {
            kind: adapter::EventKind::Scene,
            epoch: Some(next_epoch),
            revision: Some(2),
            data: json!({"type": "event", "kind": "scene", "url": "https://example.com/next"}),
        }));
        let wall = Instant::now() + WAIT_LIMIT;
        while fx.host.scene().generation == old_gen {
            assert!(
                Instant::now() < wall,
                "the scene event did not move the generation"
            );
            let now = fx.clock.advance(100);
            fx.host.step(now);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(fx.host.scene().generation, old_gen + 1, "case={case}");
        assert_eq!(fx.host.scene().epoch, next_epoch, "case={case}");
        // Simulate a late old-scene capture reply published under the old
        // generation. It must not revive the old pixels for the new scene,
        // including the URL-change case where the adapter kept the epoch.
        fx.host.frames().publish_in_scene(old.clone(), old_gen);
        assert!(
            fx.host.frames().latest().is_some(),
            "the publisher still holds the old bytes"
        );
        gate.store(true, Ordering::SeqCst);
        let wall = Instant::now() + WAIT_LIMIT;
        while seen.lock().unwrap().is_empty() {
            assert!(
                Instant::now() < wall,
                "the scene probe did not read after the change"
            );
            let now = fx.clock.now();
            fx.host.step(now);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            seen.lock().unwrap()[0],
            (true, false, None),
            "an old-generation latest frame must read as None: case={case}"
        );
        fx.host.shutdown();
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[derive(Debug)]
struct DelayedCaptures {
    inner: Arc<RecordingDevice>,
    hold: AtomicBool,
    held: Mutex<Vec<DeviceMessage>>,
    released: Mutex<Vec<DeviceMessage>>,
}

impl DelayedCaptures {
    fn new(inner: Arc<RecordingDevice>) -> Self {
        Self {
            inner,
            hold: AtomicBool::new(false),
            held: Mutex::new(Vec::new()),
            released: Mutex::new(Vec::new()),
        }
    }

    fn hold(&self, on: bool) {
        self.hold.store(on, Ordering::SeqCst);
    }

    fn held_captures(&self) -> usize {
        self.held.lock().unwrap().len()
    }

    fn release_held(&self) {
        let taken: Vec<DeviceMessage> = {
            let mut held = self.held.lock().unwrap();
            held.drain(..).collect()
        };
        self.released.lock().unwrap().extend(taken);
    }
}

impl Device for DelayedCaptures {
    fn send(&self, request: DeviceRequest, now_us: u64) -> Ticket {
        self.inner.send(request, now_us)
    }

    fn poll(&self) -> Vec<DeviceMessage> {
        let mut out: Vec<DeviceMessage> = {
            let mut released = self.released.lock().unwrap();
            released.drain(..).collect()
        };
        let hold = self.hold.load(Ordering::SeqCst);
        for message in self.inner.poll() {
            let capture = matches!(
                &message,
                DeviceMessage::Response(response) if matches!(&response.body, ResponseBody::Capture(_))
            );
            if hold && capture {
                self.held.lock().unwrap().push(message);
            } else {
                out.push(message);
            }
        }
        out
    }

    fn cancel(&self, tickets: &[Ticket]) {
        self.inner.cancel(tickets);
    }

    fn estop(&self, reason: &str) {
        self.inner.estop(reason);
    }

    fn caps(&self) -> Caps {
        self.inner.caps()
    }
}

#[test]
fn a_late_capture_reply_from_the_old_scene_is_dropped() {
    let inner = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let mut frames = SyntheticFrames::new(32, 32).with_step(0);
    frames.set_clock(NOW);
    inner.set_frames(frames);
    let device = Arc::new(DelayedCaptures::new(inner.clone()));
    device.hold(true);
    let log: Arc<Mutex<Vec<(bool, Option<u64>)>>> = Arc::new(Mutex::new(Vec::new()));
    let first_gate = Arc::new(AtomicBool::new(false));
    let second_gate = Arc::new(AtomicBool::new(false));
    let (body_log, body_first, body_second) =
        (log.clone(), first_gate.clone(), second_gate.clone());
    let body: ProgramFn = Arc::new(move |ctx: &mut ProgramCtx| {
        while !body_first.load(Ordering::SeqCst) && !ctx.cancelled() {
            std::thread::sleep(Duration::from_millis(1));
        }
        if ctx.cancelled() {
            return Ok(());
        }
        let first = ctx.latest_frame();
        body_log
            .lock()
            .unwrap()
            .push((first.is_some(), first.as_ref().map(|frame| frame.scene)));
        while !body_second.load(Ordering::SeqCst) && !ctx.cancelled() {
            std::thread::sleep(Duration::from_millis(1));
        }
        if ctx.cancelled() {
            return Ok(());
        }
        let second = ctx.latest_frame();
        body_log
            .lock()
            .unwrap()
            .push((second.is_some(), second.as_ref().map(|frame| frame.scene)));
        ctx.reply(json!({"ok": true}));
        Ok(())
    });
    let mut programs = ProgramRegistry::new();
    programs.install(program_spec(PROGRAM, Body::Thread(body)));
    let clock = Arc::new(ManualClock::new(NOW));
    let mut deps = HostDeps::new(device.clone());
    deps.programs = programs;
    deps.clock = clock.clone();
    let mut host = Host::new(base_config(), deps);
    wait_for_scene(&mut host, &clock);
    let mut config = to_function(external("go"), PROGRAM, "run");
    config.capture.feeds = vec![latest_feed(1_000)];
    let _source = host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), clock.now())
        .expect("the capture-feed probe trigger registers");
    assert_eq!(
        host.deliver(
            Event::ExternalChannel {
                channel: "go".to_owned()
            },
            clock.now()
        ),
        1
    );
    let old_epoch = host.scene().epoch;
    let old_gen = host.scene().generation;
    let wall = Instant::now() + WAIT_LIMIT;
    while device.held_captures() == 0 {
        assert!(
            Instant::now() < wall,
            "the device did not request a capture"
        );
        let now = clock.advance(100);
        host.step(now);
        std::thread::sleep(Duration::from_millis(1));
    }
    inner.push(DeviceMessage::Event(adapter::Event {
        kind: adapter::EventKind::Scene,
        epoch: Some(2),
        revision: Some(2),
        data: json!({"type": "event", "kind": "scene", "url": "https://example.com/next"}),
    }));
    let wall = Instant::now() + WAIT_LIMIT;
    while host.scene().epoch == old_epoch {
        assert!(
            Instant::now() < wall,
            "the scene event did not reach the host"
        );
        let now = clock.advance(100);
        host.step(now);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(host.scene().generation, old_gen + 1);
    let captured_before = host
        .bus()
        .snapshot(0)
        .iter()
        .filter(|event| event.kind == EventKind::FrameCaptured)
        .count();
    device.hold(false);
    device.release_held();
    let now = clock.now();
    let wall = Instant::now() + WAIT_LIMIT;
    while !host.bus().snapshot(0).iter().any(|event| {
        event.kind == EventKind::FrameDropped
            && event.data["reason"] == json!("scene changed")
            && event.data["feed"] == json!("5")
    }) {
        assert!(
            Instant::now() < wall,
            "the late old capture reply was not reported dropped"
        );
        host.step(now);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        host.frames().latest().is_none(),
        "the late old capture must not publish as the new scene frame"
    );
    let captured_after = host
        .bus()
        .snapshot(0)
        .iter()
        .filter(|event| event.kind == EventKind::FrameCaptured)
        .count();
    assert_eq!(
        captured_after, captured_before,
        "the old capture entered no timeline frame"
    );
    first_gate.store(true, Ordering::SeqCst);
    let wall = Instant::now() + WAIT_LIMIT;
    while log.lock().unwrap().is_empty() {
        assert!(
            Instant::now() < wall,
            "the waiting probe did not read after the scene change"
        );
        host.step(now);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        log.lock().unwrap()[0],
        (false, None),
        "no current-scene frame existed yet"
    );
    // A capture requested after the change is valid and must become readable.
    let wall = Instant::now() + WAIT_LIMIT;
    while host.frames().latest().is_none() {
        assert!(
            Instant::now() < wall,
            "no fresh-scene capture was published"
        );
        let next = clock.advance(100);
        host.step(next);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(host.frames().latest().unwrap().scene, 2);
    second_gate.store(true, Ordering::SeqCst);
    let wall = Instant::now() + WAIT_LIMIT;
    while log.lock().unwrap().len() < 2 {
        assert!(
            Instant::now() < wall,
            "the probe did not read the new-scene frame"
        );
        host.step(clock.now());
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(log.lock().unwrap()[1], (true, Some(2)));
    host.shutdown();
}

#[test]
fn an_expired_pin_cannot_be_delegated() {
    let gate = Arc::new(AtomicBool::new(false));
    let a_log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let b_log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let b_cell: Arc<Mutex<Option<Handle>>> = Arc::new(Mutex::new(None));
    let (body_log, body_gate, body_cell) = (a_log.clone(), gate.clone(), b_cell.clone());
    let a_body: ProgramFn = Arc::new(move |ctx: &mut ProgramCtx| {
        let pin = ctx.pin_frame(None).ok_or("the fresh pin must exist")?;
        body_log.lock().unwrap().push("pinned".to_owned());
        while !body_gate.load(Ordering::SeqCst) && !ctx.cancelled() {
            std::thread::sleep(Duration::from_millis(1));
        }
        if ctx.cancelled() {
            return Ok(());
        }
        let target = body_cell
            .lock()
            .unwrap()
            .expect("the callee was registered");
        match ctx.call_with_frame(target, json!({}), &pin) {
            Ok(ticket) => {
                let answer = ctx.wait_call(ticket);
                body_log.lock().unwrap().push(format!("ok:{answer:?}"));
            }
            Err(error) => body_log.lock().unwrap().push(format!("refused:{error:?}")),
        }
        Ok(())
    });
    let b_body_log = b_log.clone();
    let b_body: ProgramFn = Arc::new(move |ctx: &mut ProgramCtx| {
        b_body_log.lock().unwrap().push("ran".to_owned());
        ctx.reply(json!({"ran": true}));
        Ok(())
    });
    let mut programs = ProgramRegistry::new();
    programs.install(program_spec(31, Body::Thread(a_body)));
    programs.install(program_spec(32, Body::Thread(b_body)));
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let clock = Arc::new(ManualClock::new(NOW));
    let mut deps = HostDeps::new(device);
    deps.programs = programs;
    deps.clock = clock.clone();
    let mut host = Host::new(base_config(), deps);
    wait_for_scene(&mut host, &clock);
    let a = host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(to_function(external("go"), 31, "run")),
            clock.now(),
        )
        .expect("the caller Trigger registers");
    let b = host
        .register(
            1,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(to_function(callable_signal(), 32, "run")),
            clock.now(),
        )
        .expect("the callee Trigger registers");
    *b_cell.lock().unwrap() = Some(b);
    let entry = host
        .kernel()
        .resolve(32, "run")
        .expect("the callee entry exists");
    assert!(host.kernel_mut().set_call_grant(a, entry, true));
    let fresh = Arc::new(frame(1, 1, NOW));
    host.frames()
        .publish_in_scene(fresh, host.scene().generation);
    assert_eq!(
        host.deliver(
            Event::ExternalChannel {
                channel: "go".to_owned()
            },
            clock.now()
        ),
        1
    );
    let wall = Instant::now() + WAIT_LIMIT;
    while !a_log.lock().unwrap().iter().any(|line| line == "pinned") {
        assert!(Instant::now() < wall, "the pinning program did not start");
        let now = clock.advance(100);
        host.step(now);
        std::thread::sleep(Duration::from_millis(1));
    }
    // No feed declares an age for this Trigger: the contract default (1000 ms)
    // is the evidence deadline from the capture time NOW.
    let deadline = NOW + 1_000 * MS;
    assert!(
        clock.now() < deadline,
        "the pin was read while the default age still held"
    );
    clock.set(deadline);
    gate.store(true, Ordering::SeqCst);
    let wall = Instant::now() + WAIT_LIMIT;
    while a_log.lock().unwrap().len() < 2 {
        assert!(
            Instant::now() < wall,
            "the expired delegation attempt did not return"
        );
        host.step(deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    let log = a_log.lock().unwrap().clone();
    assert!(
        log.iter().any(|line| line.starts_with("refused:")),
        "the expired pin was refused by call_with_frame: {log:?}"
    );
    assert!(
        b_log.lock().unwrap().is_empty(),
        "the callee must not run for an expired pin"
    );
    host.shutdown();
}

#[test]
fn delegated_frame_reads_relay_and_actions_expire_with_the_capture() {
    let gate = Arc::new(AtomicBool::new(false));
    let b_got = Arc::new(AtomicBool::new(false));
    let b_log: Arc<Mutex<Vec<(bool, bool, bool, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let c_log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let b_cell: Arc<Mutex<Option<Handle>>> = Arc::new(Mutex::new(None));
    let c_cell: Arc<Mutex<Option<Handle>>> = Arc::new(Mutex::new(None));
    let a_body_cell = b_cell.clone();
    let a_body: ProgramFn = Arc::new(move |ctx: &mut ProgramCtx| {
        let pin = ctx
            .pin_frame(None)
            .ok_or("the caller must pin a fresh frame")?;
        let target = a_body_cell
            .lock()
            .unwrap()
            .expect("callee B was registered");
        let ticket = ctx
            .call_with_frame(target, json!({"hop": 1}), &pin)
            .map_err(|error| format!("call_with_frame: {error:?}"))?;
        let answer = ctx
            .wait_call(ticket)
            .map_err(|error| format!("wait_call: {error:?}"))?;
        if answer != json!({"ok": true}) {
            return Err(format!("unexpected B reply {answer}"));
        }
        Ok(())
    });
    let (b_body_log, b_body_got, b_body_gate, b_body_c) =
        (b_log.clone(), b_got.clone(), gate.clone(), c_cell.clone());
    let b_body: ProgramFn = Arc::new(move |ctx: &mut ProgramCtx| {
        let first = ctx
            .received_frame()
            .ok_or("B must receive the delegated frame")?;
        if first.width != 32 || first.height != 32 {
            return Err(format!(
                "unexpected delegated frame {}x{}",
                first.width, first.height
            ));
        }
        b_body_got.store(true, Ordering::SeqCst);
        while !b_body_gate.load(Ordering::SeqCst) && !ctx.cancelled() {
            std::thread::sleep(Duration::from_millis(1));
        }
        if ctx.cancelled() {
            return Ok(());
        }
        let read_expired = ctx.received_frame().is_none();
        // The plan must cover B's entire delegated region (the whole pinned frame).
        let plan = Arc::new(RoiPlan::new(&[Roi::new(0, 0, 32, 32).unwrap()]).unwrap());
        let tiles_expired = ctx.received_tiles(plan).is_none();
        let c = b_body_c.lock().unwrap().expect("sink C was registered");
        let forward_refused = ctx.forward_frame(c, json!({}), None).is_err();
        let action = match ctx.act(Action::Click { x: 8, y: 8 }) {
            Ok(status) => format!("{status:?}"),
            Err(error) => format!("{error:?}"),
        };
        b_body_log
            .lock()
            .unwrap()
            .push((read_expired, tiles_expired, forward_refused, action));
        ctx.reply(json!({"ok": true}));
        Ok(())
    });
    let c_body_log = c_log.clone();
    let c_body: ProgramFn = Arc::new(move |ctx: &mut ProgramCtx| {
        c_body_log.lock().unwrap().push("ran".to_owned());
        ctx.reply(json!({"ran": true}));
        Ok(())
    });
    let mut programs = ProgramRegistry::new();
    programs.install(program_spec(31, Body::Thread(a_body)));
    programs.install(program_spec(32, Body::Thread(b_body)));
    programs.install(program_spec(33, Body::Thread(c_body)));
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let clock = Arc::new(ManualClock::new(NOW));
    let mut deps = HostDeps::new(device.clone());
    deps.programs = programs;
    deps.clock = clock.clone();
    let mut host = Host::new(base_config(), deps);
    wait_for_scene(&mut host, &clock);
    let a = host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(to_function(external("go"), 31, "run")),
            clock.now(),
        )
        .expect("caller A registers");
    let b = host
        .register(
            1,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(to_function(callable_signal(), 32, "run")),
            clock.now(),
        )
        .expect("receiver B registers");
    let c = host
        .register(
            2,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(to_function(callable_signal(), 33, "run")),
            clock.now(),
        )
        .expect("sink C registers");
    *b_cell.lock().unwrap() = Some(b);
    *c_cell.lock().unwrap() = Some(c);
    let entry_b = host.kernel().resolve(32, "run").expect("B entry exists");
    let entry_c = host.kernel().resolve(33, "run").expect("C entry exists");
    assert!(host.kernel_mut().set_call_grant(a, entry_b, true));
    assert!(host.kernel_mut().set_call_grant(b, entry_c, true));
    let fresh = Arc::new(frame(1, 1, NOW));
    host.frames()
        .publish_in_scene(fresh, host.scene().generation);
    assert_eq!(
        host.deliver(
            Event::ExternalChannel {
                channel: "go".to_owned()
            },
            clock.now()
        ),
        1
    );
    let wall = Instant::now() + WAIT_LIMIT;
    while !b_got.load(Ordering::SeqCst) {
        assert!(
            Instant::now() < wall,
            "B did not receive the delegated frame"
        );
        let now = clock.advance(100);
        host.step(now);
        std::thread::sleep(Duration::from_millis(1));
    }
    // B inherited A's evidence deadline from the pinned capture at NOW.
    let deadline = NOW + 1_000 * MS;
    assert!(
        clock.now() < deadline,
        "the delegated frame was received within its age bound"
    );
    clock.set(deadline);
    gate.store(true, Ordering::SeqCst);
    let wall = Instant::now() + WAIT_LIMIT;
    while b_log.lock().unwrap().is_empty() {
        assert!(
            Instant::now() < wall,
            "B did not settle after the capture deadline"
        );
        host.step(deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    let result = b_log.lock().unwrap()[0].clone();
    assert!(
        result.0,
        "received_frame must be None after the inherited deadline"
    );
    assert!(
        result.1,
        "received_tiles must be None after the inherited deadline"
    );
    assert!(
        result.2,
        "forward_frame must refuse to relay after the inherited deadline"
    );
    assert!(
        result.3.contains("Stale"),
        "the child action must inherit the Stale gate: {}",
        result.3
    );
    assert!(
        c_log.lock().unwrap().is_empty(),
        "the expired relay never started C"
    );
    assert!(
        device.acts().is_empty(),
        "the Stale child action reached no device"
    );
    host.shutdown();
}

#[test]
fn a_failed_pin_does_not_bind_evidence_or_tighten_actions() {
    let outcomes: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let body_outcomes = outcomes.clone();
    let mut fx = Fixture::new(move |ctx| {
        if ctx.pin_frame(None).is_some() {
            return Err("an encoded frame must not produce a pin".to_owned());
        }
        let outcome = match ctx.act(Action::Click { x: 8, y: 8 }) {
            Ok(status) => format!("{status:?}"),
            Err(error) => format!("{error:?}"),
        };
        body_outcomes.lock().unwrap().push(outcome);
        Ok(())
    });
    let _source = fx.register("go", vec![]);
    let mut bad = frame(9, 1, NOW);
    bad.encoded = true;
    let bad = Arc::new(bad);
    fx.host
        .frames()
        .publish_in_scene(bad.clone(), fx.host.scene().generation);
    start_probe(&mut fx, "go");
    let wall = Instant::now() + WAIT_LIMIT;
    while outcomes.lock().unwrap().is_empty() {
        assert!(Instant::now() < wall, "the failed pin and click did not settle");
        fx.host
            .frames()
            .publish_in_scene(bad.clone(), fx.host.scene().generation);
        let now = fx.clock.advance(100);
        fx.host.step(now);
        std::thread::sleep(Duration::from_millis(1));
    }
    // A failed pin must add no evidence: the action is admitted without a TTL.
    assert_eq!(outcomes.lock().unwrap()[0], "Success");
    let acts = fx.device.acts();
    assert_eq!(acts.len(), 1, "the click is dispatched");
    assert_eq!(
        acts[0].ttl_ms, None,
        "a failed pin must not impose a capture deadline on later actions"
    );
    fx.host.shutdown();
}

#[test]
fn latest_reads_are_half_open_at_the_age_boundary_and_refuse_future_captures() {
    for (case, captured_us, read_at) in [
        ("exact deadline", NOW, NOW + 400 * MS),
        ("future capture", NOW + 1, NOW),
    ] {
        let seen: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
        let body_seen = seen.clone();
        let mut fx = Fixture::new(move |ctx| {
            body_seen.lock().unwrap().push(ctx.latest_frame().is_some());
            ctx.reply(json!({"ok": true}));
            Ok(())
        });
        let _source = fx.register("go", vec![latest_feed(400)]);
        let old = Arc::new(frame(3, 1, captured_us));
        fx.host
            .frames()
            .publish_in_scene(old.clone(), fx.host.scene().generation);
        start_probe(&mut fx, "go");
        fx.clock.set(read_at);
        let wall = Instant::now() + WAIT_LIMIT;
        while seen.lock().unwrap().is_empty() {
            assert!(Instant::now() < wall, "the boundary probe did not read: {case}");
            // PreRoll publishes its synthetic capture after the runner poll;
            // keep this exact-boundary sample latest for the program read.
            fx.host
                .frames()
                .publish_in_scene(old.clone(), fx.host.scene().generation);
            fx.host.step(read_at);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(seen.lock().unwrap()[0], false, "{case}");
        fx.host.shutdown();
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn a_fresh_read_after_a_scene_move_cannot_rearm_an_old_pin_or_an_action() {
    for (case, next_epoch) in [("url", 1u64), ("epoch", 2u64)] {
        let gate = Arc::new(AtomicBool::new(false));
        let read_done = Arc::new(AtomicBool::new(false));
        let log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let b_log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let b_cell: Arc<Mutex<Option<Handle>>> = Arc::new(Mutex::new(None));
        let (a_log, a_gate, a_read, a_bcell) =
            (log.clone(), gate.clone(), read_done.clone(), b_cell.clone());
        let a_body: ProgramFn = Arc::new(move |ctx: &mut ProgramCtx| {
            let pin = ctx.pin_frame(None).ok_or("the G1 pin must exist")?;
            a_log.lock().unwrap().push("pinned".to_owned());
            while !a_gate.load(Ordering::SeqCst) && !ctx.cancelled() {
                std::thread::sleep(Duration::from_millis(1));
            }
            if ctx.cancelled() {
                return Ok(());
            }
            let fresh = ctx.latest_frame();
            a_log.lock().unwrap().push(format!(
                "fresh:{:?}",
                fresh.as_ref().map(|frame| frame.scene)
            ));
            a_read.store(true, Ordering::SeqCst);
            let b = a_bcell.lock().unwrap().expect("callee B was registered");
            match ctx.call_with_frame(b, json!({}), &pin) {
                Ok(ticket) => {
                    let answer = ctx.wait_call(ticket);
                    a_log.lock().unwrap().push(format!("call-ok:{answer:?}"));
                }
                Err(error) => a_log
                    .lock()
                    .unwrap()
                    .push(format!("call-refused:{error:?}")),
            }
            let action = match ctx.act(Action::Click { x: 8, y: 8 }) {
                Ok(status) => format!("{status:?}"),
                Err(error) => format!("{error:?}"),
            };
            a_log.lock().unwrap().push(format!("act:{action}"));
            Ok(())
        });
        let b_log_body = b_log.clone();
        let b_body: ProgramFn = Arc::new(move |ctx: &mut ProgramCtx| {
            b_log_body.lock().unwrap().push("ran".to_owned());
            ctx.reply(json!({"ran": true}));
            Ok(())
        });
        let mut programs = ProgramRegistry::new();
        programs.install(program_spec(31, Body::Thread(a_body)));
        programs.install(program_spec(32, Body::Thread(b_body)));
        let mut fx = Fixture::with_programs(programs);
        let a = fx
            .host
            .register(
                0,
                Ring::Reactor,
                Rights::ALL,
                Arc::new(to_function(external("go"), 31, "run")),
                fx.clock.now(),
            )
            .expect("caller A registers");
        let b = fx
            .host
            .register(
                1,
                Ring::Reactor,
                Rights::ALL,
                Arc::new(to_function(callable_signal(), 32, "run")),
                fx.clock.now(),
            )
            .expect("callee B registers");
        *b_cell.lock().unwrap() = Some(b);
        let entry = fx.host.kernel().resolve(32, "run").expect("B entry exists");
        assert!(fx.host.kernel_mut().set_call_grant(a, entry, true));
        let old_gen = fx.host.scene().generation;
        let old = Arc::new(frame(1, 1, NOW));
        fx.host.frames().publish_in_scene(old.clone(), old_gen);
        assert_eq!(
            fx.host.deliver(
                Event::ExternalChannel {
                    channel: "go".to_owned(),
                },
                fx.clock.now(),
            ),
            1
        );
        let wall = Instant::now() + WAIT_LIMIT;
        while !log.lock().unwrap().iter().any(|line| line == "pinned") {
            assert!(Instant::now() < wall, "the pinning program did not start");
            fx.host
                .frames()
                .publish_in_scene(old.clone(), old_gen);
            let now = fx.clock.advance(100);
            fx.host.step(now);
            std::thread::sleep(Duration::from_millis(1));
        }
        fx.device.push(DeviceMessage::Event(adapter::Event {
            kind: adapter::EventKind::Scene,
            epoch: Some(next_epoch),
            revision: Some(2),
            data: json!({"type": "event", "kind": "scene", "url": "https://example.com/next"}),
        }));
        let wall = Instant::now() + WAIT_LIMIT;
        while fx.host.scene().generation == old_gen {
            assert!(Instant::now() < wall, "the scene event did not move generation");
            let now = fx.clock.advance(100);
            fx.host.step(now);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(fx.host.scene().generation, old_gen + 1, "case={case}");
        assert_eq!(fx.host.scene().epoch, next_epoch, "case={case}");
        let captured = fx.clock.now();
        let fresh = Arc::new(frame(2, next_epoch, captured));
        fx.host
            .frames()
            .publish_in_scene(fresh.clone(), fx.host.scene().generation);
        gate.store(true, Ordering::SeqCst);
        let wall = Instant::now() + WAIT_LIMIT;
        while !log
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.starts_with("act:"))
        {
            assert!(Instant::now() < wall, "the fresh read and refusals did not finish");
            fx.host
                .frames()
                .publish_in_scene(fresh.clone(), fx.host.scene().generation);
            let now = fx.clock.now();
            fx.host.step(now);
            std::thread::sleep(Duration::from_millis(1));
        }
        let lines = log.lock().unwrap().clone();
        let fresh_label = format!("fresh:Some({next_epoch})");
        assert!(
            lines.iter().any(|line| line.as_str() == fresh_label.as_str()),
            "the fresh G2 latest read must succeed: {lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.starts_with("call-refused:")),
            "the old G1 pin must stay refused after a fresh G2 read: {lines:?}"
        );
        assert!(!lines.iter().any(|line| line.starts_with("call-ok:")));
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("act:") && line.contains("Stale")),
            "a fresh G2 read must not re-arm actions in a G1 round: {lines:?}"
        );
        assert!(b_log.lock().unwrap().is_empty(), "old pin started callee: {case}");
        assert!(fx.device.acts().is_empty(), "action reached device: {case}");
        fx.host.shutdown();
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn a_fresh_read_after_a_url_move_cannot_rearm_a_delegated_frame() {
    let gate = Arc::new(AtomicBool::new(false));
    let b_got = Arc::new(AtomicBool::new(false));
    let b_log: Arc<Mutex<Vec<(Option<u64>, bool, bool, bool, String)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let c_log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let b_cell: Arc<Mutex<Option<Handle>>> = Arc::new(Mutex::new(None));
    let c_cell: Arc<Mutex<Option<Handle>>> = Arc::new(Mutex::new(None));
    let a_body_cell = b_cell.clone();
    let a_body: ProgramFn = Arc::new(move |ctx: &mut ProgramCtx| {
        let pin = ctx.pin_frame(None).ok_or("the G1 pin must exist")?;
        let target = a_body_cell.lock().unwrap().expect("callee B was registered");
        let ticket = ctx
            .call_with_frame(target, json!({"hop": 1}), &pin)
            .map_err(|error| format!("A call_with_frame: {error:?}"))?;
        let answer = ctx
            .wait_call(ticket)
            .map_err(|error| format!("A wait_call: {error:?}"))?;
        if answer != json!({"ok": true}) {
            return Err(format!("unexpected B reply {answer}"));
        }
        Ok(())
    });
    let (b_log_body, b_got_body, b_gate, b_body_c) =
        (b_log.clone(), b_got.clone(), gate.clone(), c_cell.clone());
    let b_body: ProgramFn = Arc::new(move |ctx: &mut ProgramCtx| {
        let first = ctx
            .received_frame()
            .ok_or("the old delegated frame must arrive in G1")?;
        if first.scene != 1 {
            return Err(format!("unexpected first delegated epoch {}", first.scene));
        }
        b_got_body.store(true, Ordering::SeqCst);
        while !b_gate.load(Ordering::SeqCst) && !ctx.cancelled() {
            std::thread::sleep(Duration::from_millis(1));
        }
        if ctx.cancelled() {
            return Ok(());
        }
        let fresh = ctx.latest_frame();
        let fresh_scene = fresh.as_ref().map(|frame| frame.scene);
        let read_expired = ctx.received_frame().is_none();
        let plan = Arc::new(RoiPlan::new(&[Roi::new(0, 0, 32, 32).unwrap()]).unwrap());
        let tiles_expired = ctx.received_tiles(plan).is_none();
        let c = b_body_c.lock().unwrap().expect("sink C was registered");
        let forward_refused = ctx.forward_frame(c, json!({}), None).is_err();
        let action = match ctx.act(Action::Click { x: 8, y: 8 }) {
            Ok(status) => format!("{status:?}"),
            Err(error) => format!("{error:?}"),
        };
        b_log_body
            .lock()
            .unwrap()
            .push((fresh_scene, read_expired, tiles_expired, forward_refused, action));
        ctx.reply(json!({"ok": true}));
        Ok(())
    });
    let c_log_body = c_log.clone();
    let c_body: ProgramFn = Arc::new(move |ctx: &mut ProgramCtx| {
        c_log_body.lock().unwrap().push("ran".to_owned());
        ctx.reply(json!({"ran": true}));
        Ok(())
    });
    let mut programs = ProgramRegistry::new();
    programs.install(program_spec(31, Body::Thread(a_body)));
    programs.install(program_spec(32, Body::Thread(b_body)));
    programs.install(program_spec(33, Body::Thread(c_body)));
    let mut fx = Fixture::with_programs(programs);
    let a = fx
        .host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(to_function(external("go"), 31, "run")),
            fx.clock.now(),
        )
        .expect("caller A registers");
    let b = fx
        .host
        .register(
            1,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(to_function(callable_signal(), 32, "run")),
            fx.clock.now(),
        )
        .expect("receiver B registers");
    let c = fx
        .host
        .register(
            2,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(to_function(callable_signal(), 33, "run")),
            fx.clock.now(),
        )
        .expect("sink C registers");
    *b_cell.lock().unwrap() = Some(b);
    *c_cell.lock().unwrap() = Some(c);
    let entry_b = fx.host.kernel().resolve(32, "run").expect("B entry exists");
    let entry_c = fx.host.kernel().resolve(33, "run").expect("C entry exists");
    assert!(fx.host.kernel_mut().set_call_grant(a, entry_b, true));
    assert!(fx.host.kernel_mut().set_call_grant(b, entry_c, true));
    let old_gen = fx.host.scene().generation;
    let old = Arc::new(frame(1, 1, NOW));
    fx.host.frames().publish_in_scene(old, old_gen);
    assert_eq!(
        fx.host.deliver(
            Event::ExternalChannel {
                channel: "go".to_owned(),
            },
            fx.clock.now(),
        ),
        1
    );
    let wall = Instant::now() + WAIT_LIMIT;
    while !b_got.load(Ordering::SeqCst) {
        assert!(Instant::now() < wall, "B did not receive the G1 delegated frame");
        let now = fx.clock.advance(100);
        fx.host.step(now);
        std::thread::sleep(Duration::from_millis(1));
    }
    fx.device.push(DeviceMessage::Event(adapter::Event {
        kind: adapter::EventKind::Scene,
        epoch: Some(1),
        revision: Some(2),
        data: json!({"type": "event", "kind": "scene", "url": "https://example.com/next"}),
    }));
    let wall = Instant::now() + WAIT_LIMIT;
    while fx.host.scene().generation == old_gen {
        assert!(Instant::now() < wall, "the URL-only scene move did not bump generation");
        let now = fx.clock.advance(100);
        fx.host.step(now);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(fx.host.scene().epoch, 1, "the URL-only move keeps the epoch");
    let fresh = Arc::new(frame(2, 1, fx.clock.now()));
    fx.host
        .frames()
        .publish_in_scene(fresh, fx.host.scene().generation);
    gate.store(true, Ordering::SeqCst);
    let wall = Instant::now() + WAIT_LIMIT;
    while b_log.lock().unwrap().is_empty() {
        assert!(Instant::now() < wall, "B did not settle after its fresh G2 read");
        let now = fx.clock.now();
        fx.host.step(now);
        std::thread::sleep(Duration::from_millis(1));
    }
    let result = b_log.lock().unwrap()[0].clone();
    assert_eq!(result.0, Some(1), "B fresh-read the current URL-only generation");
    assert!(result.1, "an old delegated frame stays unreadable after fresh G2 read");
    assert!(result.2, "old delegated tiles stay unreadable after fresh G2 read");
    assert!(result.3, "an old delegated resource cannot be relayed after fresh G2 read");
    assert!(
        result.4.contains("Stale"),
        "child actions stay Stale after a fresh G2 read: {}",
        result.4
    );
    assert!(c_log.lock().unwrap().is_empty(), "old resource never started C");
    assert!(fx.device.acts().is_empty(), "the Stale child action reached no device");
    fx.host.shutdown();
}

#[test]
fn parent_validity_truncates_the_deadline_inherited_by_a_frame_child() {
    let gate = Arc::new(AtomicBool::new(false));
    let b_got = Arc::new(AtomicBool::new(false));
    let b_log: Arc<Mutex<Vec<(bool, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let b_cell: Arc<Mutex<Option<Handle>>> = Arc::new(Mutex::new(None));
    let a_body_cell = b_cell.clone();
    let a_body: ProgramFn = Arc::new(move |ctx: &mut ProgramCtx| {
        let pin = ctx.pin_frame(None).ok_or("the fresh pin must exist")?;
        let target = a_body_cell.lock().unwrap().expect("child B was registered");
        let ticket = ctx
            .call_with_frame(target, json!({}), &pin)
            .map_err(|error| format!("A call_with_frame: {error:?}"))?;
        let answer = ctx
            .wait_call(ticket)
            .map_err(|error| format!("A wait_call: {error:?}"))?;
        if answer != json!({"ok": true}) {
            return Err(format!("unexpected B reply {answer}"));
        }
        Ok(())
    });
    let (b_log_body, b_got_body, b_gate) = (b_log.clone(), b_got.clone(), gate.clone());
    let b_body: ProgramFn = Arc::new(move |ctx: &mut ProgramCtx| {
        let first = ctx
            .received_frame()
            .ok_or("the child must receive the frame before validity expires")?;
        if first.scene != 1 {
            return Err(format!("unexpected delegated epoch {}", first.scene));
        }
        b_got_body.store(true, Ordering::SeqCst);
        while !b_gate.load(Ordering::SeqCst) && !ctx.cancelled() {
            std::thread::sleep(Duration::from_millis(1));
        }
        if ctx.cancelled() {
            return Ok(());
        }
        let read_expired = ctx.received_frame().is_none();
        let action = match ctx.act(Action::Click { x: 8, y: 8 }) {
            Ok(status) => format!("{status:?}"),
            Err(error) => format!("{error:?}"),
        };
        b_log_body.lock().unwrap().push((read_expired, action));
        ctx.reply(json!({"ok": true}));
        Ok(())
    });
    let mut programs = ProgramRegistry::new();
    programs.install(program_spec(31, Body::Thread(a_body)));
    programs.install(program_spec(32, Body::Thread(b_body)));
    let mut fx = Fixture::with_programs(programs);
    let mut a_config = to_function(external("go"), 31, "run");
    // The parent opportunity is NOW; the sample was captured 50 ms later.
    // Validity (100 ms from the opportunity) ends at NOW+100 ms, while the
    // capture evidence itself is still fresh until NOW+150 ms. The child must
    // inherit the earlier absolute deadline.
    a_config.validity.max_age_ms = Some(100);
    let a = fx
        .host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(a_config),
            fx.clock.now(),
        )
        .expect("caller A registers");
    let b = fx
        .host
        .register(
            1,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(to_function(callable_signal(), 32, "run")),
            fx.clock.now(),
        )
        .expect("child B registers");
    *b_cell.lock().unwrap() = Some(b);
    let entry = fx.host.kernel().resolve(32, "run").expect("B entry exists");
    assert!(fx.host.kernel_mut().set_call_grant(a, entry, true));
    let old = Arc::new(frame(1, 1, NOW + 50 * MS));
    fx.host
        .frames()
        .publish_in_scene(old, fx.host.scene().generation);
    assert_eq!(
        fx.host.deliver(
            Event::ExternalChannel {
                channel: "go".to_owned(),
            },
            fx.clock.now(),
        ),
        1
    );
    let start = NOW + 60 * MS;
    fx.clock.set(start);
    let wall = Instant::now() + WAIT_LIMIT;
    while !b_got.load(Ordering::SeqCst) {
        assert!(Instant::now() < wall, "B did not receive the parent frame in time");
        fx.host.step(start);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(fx.clock.now(), start);
    assert!(start < NOW + 100 * MS, "the child received before the parent validity ended");
    fx.clock.set(NOW + 100 * MS);
    gate.store(true, Ordering::SeqCst);
    let wall = Instant::now() + WAIT_LIMIT;
    while b_log.lock().unwrap().is_empty() {
        assert!(Instant::now() < wall, "B did not settle at the parent validity boundary");
        fx.host.step(NOW + 100 * MS);
        std::thread::sleep(Duration::from_millis(1));
    }
    let result = b_log.lock().unwrap()[0].clone();
    assert!(
        result.0,
        "the child frame read must be refused at the parent validity deadline"
    );
    assert!(
        result.1.contains("Stale"),
        "the child action must be Stale at the parent validity deadline: {}",
        result.1
    );
    assert!(fx.device.acts().is_empty(), "the Stale child action reached no device");
    fx.host.shutdown();
}
