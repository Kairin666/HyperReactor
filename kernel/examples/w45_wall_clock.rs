//! W4.5 real wall-clock diagnostic at 1280x720 (not a replacement for the
//! acceptance suite). It drives the real `Host` with `MonotonicClock`, a
//! synthetic 720p device that delivers raw frames after a real capture
//! latency, and the real encoder pool (JPEG/Base64, plus flow when asked).
//! After each (fps, format group), it prints one W45ROUND per assembled
//! round and a W45WALL summary including missing samples and aborted rounds.
//! The last 300 ms let outstanding work settle without starting extra rounds.
//!
//! Run this command from the repository root.
//! cargo run --locked --release --manifest-path kernel/Cargo.toml --all-features --example w45_wall_clock -- \
//!   --rounds 12 --lead-us 30000 --delay-us 15000 --window-ms 200 --period-ms 400
use hyperreactor_kernel::{
    Rights, Ring,
    adapter::{
        self, ActReply, ActStatus, CandidateReply, Caps, CaptureReply, CaptureRequest, Device, DeviceMessage,
        DeviceRequest, Frame, ImageGeometry, Rect, Response, ResponseBody, Ticket,
    },
    contract::{
        TriggerConfig,
        config::{
            BlockKind, BlockSpec, FeedSpec as ContractFeed, FeedWindow, Protocol, RenewMode, RpmClass,
            SourceKind, TargetKind,
        },
    },
    host::{
        Clock, Host, HostDeps, MonotonicClock,
        config::HostConfig,
        testing::{RecordingOutput, scene},
    },
    obs::{EventKind, Subscription},
    security::{Mode as SecurityMode, Policy as SecurityPolicy, Rule},
    transport::{
        TransportEvent,
        testing::{ScriptedTransport, Step},
    },
};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex, PoisonError},
    thread,
    time::{Duration, Instant},
};

const WIDTH: u32 = 1280;
const HEIGHT: u32 = 720;
const FIRST_MS: u64 = 1_000;
const SETTLE_MS: u64 = 300;

struct Pending {
    ticket: Ticket,
    request: CaptureRequest,
    started_us: u64,
    ready_at: Instant,
}

struct DevState {
    scene: adapter::SceneInfo,
    next_ticket: u64,
    pending: Vec<Pending>,
    messages: VecDeque<DeviceMessage>,
    captures: u64,
    sequence: u64,
    gen_ns_total: u128,
    gen_calls: u64,
}

struct WallDevice {
    state: Mutex<DevState>,
    delay: Duration,
}

impl WallDevice {
    fn new(scene: adapter::SceneInfo, delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(DevState {
                scene,
                next_ticket: 0,
                pending: Vec::new(),
                messages: VecDeque::new(),
                captures: 0,
                sequence: 0,
                gen_ns_total: 0,
                gen_calls: 0,
            }),
            delay,
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, DevState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn captures(&self) -> u64 {
        self.lock().captures
    }

    fn generation_us_avg(&self) -> u64 {
        let state = self.lock();
        if state.gen_calls == 0 {
            0
        } else {
            (state.gen_ns_total / state.gen_calls as u128 / 1_000) as u64
        }
    }
}

fn raw_frame(sequence: u64) -> Vec<u8> {
    let mut out = vec![0u8; WIDTH as usize * HEIGHT as usize * 4];
    for pixel in out.chunks_exact_mut(4) {
        pixel.copy_from_slice(&[24, 28, 36, 255]);
    }
    let side = 128u32;
    let span = WIDTH - side - 24;
    let x0 = 8 + (sequence as u32).wrapping_mul(11) % span;
    let y0 = (HEIGHT - side) / 2;
    for dy in 0..side {
        let y = y0 + dy;
        for dx in 0..side {
            let x = x0 + dx;
            let i = ((y * WIDTH + x) * 4) as usize;
            let r = 150 + (x * 7 + y * 3) % 80;
            let g = 130 + (x * 5 + y * 11) % 80;
            let b = 50 + (x + y) % 70;
            out[i] = r as u8;
            out[i + 1] = g as u8;
            out[i + 2] = b as u8;
            out[i + 3] = 255;
        }
    }
    out
}

impl Device for WallDevice {
    fn send(&self, request: DeviceRequest, now_us: u64) -> Ticket {
        let mut state = self.lock();
        state.next_ticket += 1;
        let ticket = Ticket::new(state.next_ticket);
        match request {
            DeviceRequest::Scene => {
                let scene = state.scene.clone();
                state.messages.push_back(DeviceMessage::Response(Response {
                    ticket,
                    sent_us: now_us,
                    body: ResponseBody::Scene(scene),
                }));
            }
            DeviceRequest::Capture(capture) => {
                state.captures += 1;
                state.pending.push(Pending {
                    ticket,
                    request: capture,
                    started_us: now_us,
                    ready_at: Instant::now() + self.delay,
                });
            }
            DeviceRequest::Candidates { .. } => state.messages.push_back(DeviceMessage::Response(Response {
                ticket,
                sent_us: now_us,
                body: ResponseBody::Candidates(CandidateReply::unversioned(Vec::new())),
            })),
            DeviceRequest::Eval { .. } => state.messages.push_back(DeviceMessage::Response(Response {
                ticket,
                sent_us: now_us,
                body: ResponseBody::Eval(serde_json::Value::Null),
            })),
            DeviceRequest::Release(_) => state.messages.push_back(DeviceMessage::Response(Response {
                ticket,
                sent_us: now_us,
                body: ResponseBody::Release(Vec::new()),
            })),
            DeviceRequest::Act(_) => state.messages.push_back(DeviceMessage::Response(Response {
                ticket,
                sent_us: now_us,
                body: ResponseBody::Act(ActReply {
                    status: ActStatus::Applied,
                    detail: String::new(),
                    code: None,
                    started_us: now_us,
                    finished_us: now_us,
                }),
            })),
        }
        ticket
    }

    fn poll(&self) -> Vec<DeviceMessage> {
        let mut state = self.lock();
        let now = Instant::now();
        let mut index = 0;
        while index < state.pending.len() {
            if state.pending[index].ready_at <= now {
                let pending = state.pending.remove(index);
                state.sequence += 1;
                let sequence = state.sequence;
                let roi = pending.request.roi.unwrap_or(Rect {
                    x: 0,
                    y: 0,
                    width: WIDTH,
                    height: HEIGHT,
                });
                let geometry = ImageGeometry::new(
                    roi,
                    roi.x,
                    roi.y,
                    pending.request.scale,
                    1.0,
                    roi.width,
                    roi.height,
                    WIDTH,
                    HEIGHT,
                )
                .ok();
                let gen_start = Instant::now();
                let bytes = raw_frame(sequence);
                state.gen_ns_total += gen_start.elapsed().as_nanos();
                state.gen_calls += 1;
                let frame = Frame {
                    w: roi.width,
                    h: roi.height,
                    format: "raw".to_owned(),
                    bytes,
                };
                state.messages.push_back(DeviceMessage::Response(Response {
                    ticket: pending.ticket,
                    sent_us: pending.started_us,
                    body: ResponseBody::Capture(CaptureReply {
                        frame,
                        geometry,
                        started_us: pending.started_us,
                        finished_us: pending.started_us,
                    }),
                }));
            } else {
                index += 1;
            }
        }
        state.messages.drain(..).collect()
    }

    fn cancel(&self, _tickets: &[Ticket]) {}

    fn estop(&self, _reason: &str) {}

    fn caps(&self) -> Caps {
        Caps {
            device: "w45-wall-synthetic".to_owned(),
            version: "1".to_owned(),
            ops: Vec::new(),
            formats: vec!["raw".to_owned()],
            scales: vec!["device".to_owned(), "css".to_owned()],
            events: Vec::new(),
            raw: serde_json::Value::Null,
        }
    }
}

fn open_policy() -> SecurityPolicy {
    let mut policy = SecurityPolicy::default();
    for rule in [
        Rule::TargetIdentity,
        Rule::HitTestMissing,
        Rule::HitTestFailed,
        Rule::UnidentifiedTarget,
    ] {
        policy.set(rule, SecurityMode::Off);
    }
    policy
}

struct Options {
    rounds: u32,
    lead_us: u64,
    delay_us: u64,
    window_ms: u64,
    period_ms: u64,
    fps: Vec<f64>,
    modes: Vec<(&'static str, Vec<&'static str>)>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            rounds: 12,
            lead_us: 30_000,
            delay_us: 15_000,
            window_ms: 200,
            period_ms: 400,
            fps: vec![10.0, 20.0, 30.0, 50.0],
            modes: vec![("deterministic_raw", vec!["raw"]), ("real_encoder_raw_flow", vec!["raw", "flow"])],
        }
    }
}

fn trigger_config(options: &Options, fps: f64, formats: &[&str]) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Periodic;
    config.source.first_ms = Some(FIRST_MS);
    config.source.period_ms = Some(options.period_ms);
    config.limits.budget.rpm_class = RpmClass::Reserved;
    // Cap work at the source. Filtering the results would still let short
    // periods add extra rounds while the final samples settle.
    config.limits.max_fires = Some(options.rounds);
    config.lifecycle.renew_mode = RenewMode::Auto;
    config.limits.expires_at_us = Some(u64::MAX / 2);
    config.target.kind = TargetKind::Llm;
    config.inference.protocol = Protocol::Functions;
    config.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "w45 wall clock diagnostic".to_owned(),
        ..BlockSpec::default()
    }];
    config.capture.feeds = vec![ContractFeed {
        id: 1,
        window: FeedWindow {
            preroll_ms: Some(options.window_ms),
            fps: Some(fps),
            ..FeedWindow::default()
        },
        formats: formats.iter().map(|name| (*name).to_owned()).collect(),
        ..ContractFeed::default()
    }];
    config.schedule.max_inflight = Some(1);
    config.context.follow = false;
    config
}

#[test]
fn short_periods_cannot_add_rounds_during_settlement() {
    for rounds in [1, 3, 12] {
        let options = Options { rounds, period_ms: 100, ..Options::default() };
        let config = trigger_config(&options, 10.0, &["raw"]);
        assert_eq!(config.source.period_ms, Some(100));
        assert_eq!(config.limits.max_fires, Some(rounds));
        assert!(hyperreactor_kernel::contract::validate(&config).is_ok());
    }
}

fn number_arg<T: std::str::FromStr>(args: &mut impl Iterator<Item = String>, name: &str) -> Result<T, String> {
    args.next()
        .ok_or_else(|| format!("{name} needs a value"))?
        .parse()
        .map_err(|_| format!("{name} needs an in-range unsigned integer"))
}

fn parse_options(mut args: impl Iterator<Item = String>) -> Result<(Options, Duration), String> {
    let mut options = Options::default();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--rounds" => options.rounds = number_arg(&mut args, &arg)?,
            "--lead-us" => options.lead_us = number_arg(&mut args, &arg)?,
            "--delay-us" => options.delay_us = number_arg(&mut args, &arg)?,
            "--window-ms" => options.window_ms = number_arg(&mut args, &arg)?,
            "--period-ms" => options.period_ms = number_arg(&mut args, &arg)?,
            "--fps" => {
                options.fps = args
                    .next()
                    .ok_or("--fps needs a comma list")?
                    .split(',')
                    .map(|value| {
                        value
                            .parse::<f64>()
                            .map_err(|_| format!("invalid --fps value {value:?}"))
                    })
                    .collect::<Result<_, _>>()?;
            }
            "--modes" => {
                let text = args.next().ok_or("--modes needs a comma list")?;
                options.modes = text
                    .split(',')
                    .map(|name| match name {
                        "raw" => Ok(("deterministic_raw", vec!["raw"])),
                        "raw+flow" => Ok(("real_encoder_raw_flow", vec!["raw", "flow"])),
                        other => Err(format!("unknown mode {other:?}")),
                    })
                    .collect::<Result<_, _>>()?;
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }

    // Validate every requested combination before starting the first one.
    for (_, formats) in &options.modes {
        for &fps in &options.fps {
            let config = trigger_config(&options, fps, formats);
            hyperreactor_kernel::contract::validate(&config).map_err(|errors| {
                errors
                    .iter()
                    .map(|error| format!("{}: {}", error.path, error.message))
                    .collect::<Vec<_>>()
                    .join(", ")
            })?;
        }
    }
    // The host clock uses microseconds. Refuse times that would saturate it
    // or wrap the wall-clock run length before conversion to a Duration.
    let max_ms = u64::MAX / 1_000;
    if options.period_ms > max_ms || options.window_ms > max_ms {
        return Err("period and window must fit the host clock".into());
    }
    let intervals = options.rounds.checked_sub(1).ok_or("--rounds must be positive")?;
    let run_ms = u64::from(intervals)
        .checked_mul(options.period_ms)
        .and_then(|ms| ms.checked_add(FIRST_MS + SETTLE_MS))
        .filter(|ms| *ms <= max_ms)
        .ok_or("the requested run exceeds the host clock")?;
    Ok((options, Duration::from_millis(run_ms)))
}

#[test]
fn wall_clock_options_preserve_defaults_and_exact_intervals() {
    let (defaults, time) = parse_options(std::iter::empty()).unwrap();
    assert_eq!(defaults.rounds, 12);
    assert_eq!(time, Duration::from_millis(5_700));
    let (options, time) = parse_options(
        [
            "--rounds",
            "3",
            "--period-ms",
            "100",
            "--delay-us",
            "0",
            "--lead-us",
            "0",
            "--fps",
            "0.1,120",
            "--modes",
            "raw+flow,raw",
        ]
        .into_iter()
        .map(String::from),
    )
    .unwrap();
    assert_eq!((options.rounds, options.delay_us, options.lead_us), (3, 0, 0));
    assert_eq!(options.fps, [0.1, 120.0]);
    assert_eq!(options.modes[0].1, ["raw", "flow"]);
    assert_eq!(options.modes[1].1, ["raw"]);
    assert_eq!(time, Duration::from_millis(1_500));
}

#[test]
fn invalid_wall_clock_plans_fail_before_any_round() {
    for (flag, value) in [
        ("--rounds", "0"),
        ("--rounds", "4294967297"),
        ("--rounds", "-1"),
        ("--period-ms", "0"),
        ("--window-ms", "0"),
        ("--delay-us", "-1"),
        ("--fps", "10,NaN"),
        ("--fps", "0"),
        ("--fps", "121"),
        ("--fps", "10,"),
        ("--modes", "raw,unknown"),
        ("--unknown", "10"),
    ] {
        assert!(
            parse_options([flag, value].into_iter().map(String::from)).is_err(),
            "{flag} {value}"
        );
    }
    assert!(parse_options(["--lead-us"].into_iter().map(String::from)).is_err());
    for period in ["4294967295", "10000000000000"] {
        let args = ["--rounds", "4294967295", "--period-ms", period];
        assert!(parse_options(args.into_iter().map(String::from)).is_err());
    }
}

// The host retains only a bounded suffix of its events. Drain a cursor as
// the run progresses. Retain only the fields used in the report.
#[derive(Default)]
struct Measurements {
    started: usize,
    committed: usize,
    aborted: usize,
    assembled: Vec<RoundSample>,
    capture_latencies: Vec<u64>,
    lead_vals: Vec<u64>,
    selected_complete: usize,
    missing: BTreeMap<String, usize>,
    dropped: BTreeMap<String, usize>,
}

struct RoundSample {
    at_us: u64,
    complete: bool,
    planned: u64,
    filled: u64,
    unique: u64,
    missing: u64,
    ready_hits: u64,
    post_encodes: u64,
}

impl Measurements {
    fn collect(&mut self, cursor: &mut Subscription) -> Result<(), String> {
        let events = cursor.poll();
        if cursor.lagged() != 0 {
            return Err(format!("wall-clock diagnostic lost {} events before collection", cursor.lagged()));
        }
        for event in events {
            match event.kind {
                EventKind::RoundStarted => self.started += 1,
                EventKind::RoundCommitted => self.committed += 1,
                EventKind::RoundAborted => self.aborted += 1,
                EventKind::RoundAssembled => {
                    let media = &event.data["media"][0];
                    let number = |key: &str| media[key].as_u64().unwrap_or(0);
                    self.assembled.push(RoundSample {
                        at_us: event.at_us,
                        complete: media["complete"].as_bool().unwrap_or(false),
                        planned: number("planned"),
                        filled: number("filled"),
                        unique: number("unique"),
                        missing: number("missing"),
                        ready_hits: number("ready_hits"),
                        post_encodes: number("post_trigger_encodes"),
                    });
                }
                EventKind::FrameCaptured => {
                    let captured = event.data["captured_us"].as_u64().unwrap_or(event.at_us);
                    self.capture_latencies.push(event.at_us.saturating_sub(captured));
                }
                EventKind::FrameSelected => {
                    if let Some(deadline) = event.data["deadline_us"].as_u64() {
                        self.lead_vals.push(deadline.saturating_sub(event.at_us));
                        if event.data["complete"].as_bool() == Some(true) {
                            self.selected_complete += 1;
                        }
                    }
                }
                EventKind::FrameMissing | EventKind::FrameDropped => {
                    let reasons = if event.kind == EventKind::FrameMissing { &mut self.missing } else { &mut self.dropped };
                    let reason = event.data["reason"].as_str().unwrap_or("(no reason field)");
                    *reasons.entry(reason.to_owned()).or_default() += 1;
                }
                _ => {}
            }
        }
        Ok(())
    }
}

#[test]
fn wall_clock_counts_span_ring_wraps_without_double_counting() {
    use hyperreactor_kernel::obs::EventBus;
    use serde_json::json;
    let bus = EventBus::new(3);
    let mut cursor = bus.subscribe();
    let mut samples = Measurements::default();
    for i in 1..=5 {
        bus.emit(i, EventKind::RoundStarted, None, None, json!(null));
        bus.emit(i, EventKind::RoundAssembled, None, None, json!({"media": [{"complete": true, "filled": i}]}));
        bus.emit(i, EventKind::RoundCommitted, None, None, json!(null));
        samples.collect(&mut cursor).unwrap();
        samples.collect(&mut cursor).unwrap();
    }
    bus.emit(12, EventKind::FrameCaptured, None, None, json!({"captured_us": 8}));
    bus.emit(15, EventKind::FrameSelected, None, None, json!({"deadline_us": 20, "complete": true}));
    bus.emit(16, EventKind::FrameSelected, None, None, json!({"complete": true}));
    samples.collect(&mut cursor).unwrap();
    bus.emit(17, EventKind::RoundAborted, None, None, json!(null));
    bus.emit(18, EventKind::FrameDropped, None, None, json!({"reason": "capacity"}));
    bus.emit(19, EventKind::FrameMissing, None, None, json!({}));
    samples.collect(&mut cursor).unwrap();
    assert!(bus.dropped() > 0);
    assert_eq!((samples.started, samples.committed, samples.aborted), (5, 5, 1));
    assert_eq!(samples.assembled.iter().map(|s| s.filled).collect::<Vec<_>>(), [1, 2, 3, 4, 5]);
    assert_eq!(samples.capture_latencies, [4]);
    assert_eq!(samples.lead_vals, [5]);
    assert_eq!(samples.selected_complete, 1);
    assert_eq!(samples.dropped["capacity"], 1);
    assert_eq!(samples.missing["(no reason field)"], 1);
}

#[test]
fn a_lagging_wall_clock_reader_cannot_publish_a_partial_summary() {
    let bus = hyperreactor_kernel::obs::EventBus::new(1);
    let mut cursor = bus.subscribe();
    let mut samples = Measurements::default();
    for i in 1..=2 {
        bus.emit(i, EventKind::RoundStarted, None, None, serde_json::Value::Null);
    }
    assert!(samples.collect(&mut cursor).is_err());
    assert_eq!(samples.started, 0);
}

fn main() -> Result<(), String> {
    let (options, run_for) = parse_options(std::env::args().skip(1)).unwrap_or_else(|error| {
        eprintln!("w45_wall_clock: {error}");
        std::process::exit(2);
    });
    println!(
        "W45WALL_ENV width={WIDTH} height={HEIGHT} clock=MonotonicClock delay_us={} lead_us={} window_ms={} period_ms={} rounds={} logical_cpus={}",
        options.delay_us,
        options.lead_us,
        options.window_ms,
        options.period_ms,
        options.rounds,
        thread::available_parallelism().map_or(1, |count| count.get()),
    );
    for (mode, formats) in &options.modes {
        for &fps in &options.fps {
            let mut scene = scene("https://example.com/w45-wall-clock", 1, 1);
            scene.viewport = adapter::Viewport { w: WIDTH, h: HEIGHT, dpr: 1.0 };
            let device = WallDevice::new(scene, Duration::from_micros(options.delay_us));
            let transport = ScriptedTransport::repeating(vec![Step::Event(TransportEvent::Completed { usage: None })]);
            let mut config = HostConfig::default();
            config.tools.enabled = false;
            config.concurrency.slots = 8;
            config.security.policy = open_policy();
            config.preroll.lead_us = options.lead_us;
            config.preroll.retention_us = 2_000_000;
            let clock = Arc::new(MonotonicClock::new());
            let mut deps = HostDeps::new(device.clone());
            deps.model = Some(Arc::new(transport.clone()));
            deps.clock = clock.clone();
            deps.output = Arc::new(RecordingOutput::new());
            let mut host = Host::new(config, deps);
            let mut cursor = host.bus().subscribe();
            let mut samples = Measurements::default();
            let trigger = trigger_config(&options, fps, formats);
            host.register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), clock.now_us())
                .expect("the periodic wall-clock Trigger registers");
            for _ in 0..2_000 {
                if host.scene().observed {
                    break;
                }
                host.step(clock.now_us());
                thread::sleep(Duration::from_micros(200));
            }
            assert!(host.scene().observed, "the synthetic device reported its scene");
            let started_wall = Instant::now();
            // (deadline_us -> (observed_now_us, submitted_us, complete, missing))
            let mut prepared_seen: BTreeMap<u64, (u64, u64, bool, usize)> = BTreeMap::new();
            while started_wall.elapsed() < run_for {
                let now = clock.now_us();
                host.step(now);
                for block in host.preroll().prepared() {
                    prepared_seen.entry(block.deadline_us).or_insert((now, block.prepared_us, block.complete, block.missing.len()));
                }
                samples.collect(&mut cursor)?;
                thread::sleep(Duration::from_micros(200));
            }
            let wall_ms = started_wall.elapsed().as_millis();
            samples.collect(&mut cursor)?;
            let Measurements {
                started, committed, aborted, assembled, capture_latencies, lead_vals, selected_complete,
                missing: missing_reasons, dropped: dropped_reasons,
            } = samples;
            let (mut planned, mut filled, mut unique, mut missing, mut ready_hits, mut post_encodes) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
            let mut complete_rounds = 0u32;
            for (index, sample) in assembled.iter().enumerate() {
                let complete = sample.complete;
                planned += sample.planned;
                filled += sample.filled;
                unique += sample.unique;
                missing += sample.missing;
                ready_hits += sample.ready_hits;
                post_encodes += sample.post_encodes;
                if complete {
                    complete_rounds += 1;
                }
                println!(
                    "W45ROUND mode={mode} fps={fps} lead_us={} delay_us={} round={index} at_us={} complete={complete} planned={} filled={} unique={} missing={} ready_hits={} post_trigger_encodes={}",
                    options.lead_us,
                    options.delay_us,
                    sample.at_us,
                    sample.planned,
                    sample.filled,
                    sample.unique,
                    sample.missing,
                    sample.ready_hits,
                    sample.post_encodes,
                );
            }
            let ready = host.preroll().ready_stats();
            let capture_avg = if capture_latencies.is_empty() { 0 } else { capture_latencies.iter().sum::<u64>() / capture_latencies.len() as u64 };
            let lead_avg = if lead_vals.is_empty() { 0 } else { lead_vals.iter().sum::<u64>() / lead_vals.len() as u64 };
            let prepared_blocks: Vec<&(u64, u64, bool, usize)> = prepared_seen.values().collect();
            let encode_obs: Vec<u64> = prepared_blocks.iter().map(|(observed, submitted, _, _)| observed.saturating_sub(*submitted)).collect();
            let encode_avg = if encode_obs.is_empty() { 0 } else { encode_obs.iter().sum::<u64>() / encode_obs.len() as u64 };
            let ready_in_time = prepared_seen.iter().filter(|(deadline, (observed, _, _, _))| observed < *deadline).count();
            let ready_late = prepared_seen.len() - ready_in_time;
            let margins: Vec<i64> = prepared_seen.iter().map(|(deadline, (observed, _, _, _))| *deadline as i64 - *observed as i64).collect();
            let margin_avg = if margins.is_empty() { 0 } else { margins.iter().sum::<i64>() / margins.len() as i64 };
            let observed_complete = prepared_blocks.iter().filter(|(_, _, complete, _)| *complete).count();
            println!(
                "W45STAGES mode={mode} fps={fps} captured={} capture_latency_us_avg={capture_avg} capture_latency_us_min={} capture_latency_us_max={} gen_avg_us={} selected={} selected_complete={} submit_lead_us_avg={lead_avg} submit_lead_us_min={} submit_lead_us_max={} prepared_blocks={} prepared_complete={observed_complete} observed_before_deadline={ready_in_time} observed_late={ready_late} submit_to_observed_us_avg={encode_avg} submit_to_observed_us_min={} submit_to_observed_us_max={} deadline_margin_us_avg={margin_avg} deadline_margin_us_min={} deadline_margin_us_max={} missing_prepared={}",
                capture_latencies.len(),
                capture_latencies.iter().min().copied().unwrap_or(0),
                capture_latencies.iter().max().copied().unwrap_or(0),
                device.generation_us_avg(),
                lead_vals.len(),
                selected_complete,
                lead_vals.iter().min().copied().unwrap_or(0),
                lead_vals.iter().max().copied().unwrap_or(0),
                prepared_seen.len(),
                encode_obs.iter().min().copied().unwrap_or(0),
                encode_obs.iter().max().copied().unwrap_or(0),
                margins.iter().min().copied().unwrap_or(0),
                margins.iter().max().copied().unwrap_or(0),
                prepared_blocks.iter().filter(|(_, _, complete, missing)| !*complete || *missing > 0).count(),
            );
            println!(
                "W45WALL mode={mode} fps={fps} lead_us={} delay_us={} rounds={} started={started} assembled={} committed={committed} aborted={aborted} complete_rounds={complete_rounds} planned={planned} filled={filled} unique={unique} missing={missing} ready_hits={ready_hits} post_trigger_encodes={post_encodes} image_url_calls={} captures={} requests={} ready_store_hits={} ready_store_misses={} ready_store_rejected={} missing_events={} dropped_events={} wall_ms={wall_ms}",
                options.lead_us,
                options.delay_us,
                options.rounds,
                assembled.len(),
                host.image_url_calls(),
                device.captures(),
                transport.requests().len(),
                ready.hits,
                ready.misses,
                ready.rejected,
                missing_reasons.values().sum::<usize>(),
                dropped_reasons.values().sum::<usize>(),
            );
            for (reasons, label) in [(missing_reasons, "missing"), (dropped_reasons, "dropped")] {
                if !reasons.is_empty() {
                    let text: Vec<String> = reasons.iter().map(|(reason, count)| format!("{count}x {reason}")).collect();
                    println!("W45REASONS mode={mode} fps={fps} kind={label} {}", text.join(" | "));
                }
            }
            drop(host);
        }
    }
    Ok(())
}
