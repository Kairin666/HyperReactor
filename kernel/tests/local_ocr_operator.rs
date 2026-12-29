//! Local OCR operator + Trigger/change_watch shared semantics.
//!
//! The OCR program here is a real in-process Program (Body::Thread) registered
//! through the public Host API. It reads the changed sample with
//! ProgramCtx::change_frame(), sends that RGBA8 frame through the independent
//! Rust -> Python JSONL bridge (kernel/src/local_ocr.rs), and publishes only
//! the validated structured result with ProgramCtx::signal. The Host therefore
//! performs the actual permission, evidence-age and scene-generation checks at
//! commit. No Host scheduling / trigger core file is changed.
//!
//! Deterministic tests use tools/local_ocr/fake_ocr_worker.py (same protocol,
//! no GPU). The #[ignore] tests at the bottom need a local CUDA GPU, the
//! installed EasyOCR 1.7.2 + cached ~/.EasyOCR/model files and Python 3.14.
//! Run them with:
//!   cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features \
//!     --test local_ocr_operator -- --ignored --test-threads=1 --nocapture

use hyperreactor_kernel::{
    Handle, Rights, Ring,
    adapter::{self, CaptureReply, DeviceMessage, Frame},
    change::NoiseFilter,
    contract::{
        TriggerConfig,
        config::{
            BlockKind, BlockSpec, ExternalSpec, FeedSpec, FeedWindow, FrameChangeSpec,
            LatestWindow, Policy as QueuePolicy, ProgramRef, Protocol, RenewMode, RpmClass,
            Scale, SignalSpec, SourceKind, TargetKind,
        },
    },
    entries::Access,
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        program::{Body, EntrySpec, ProgramCtx, ProgramRegistry, ProgramSpec},
        testing::{RecordingDevice, scene},
    },
    local_ocr::{
        OcrConfig, OcrError, OcrFrame, OcrOutcome, OcrRequest, OcrResult, OcrWorker, wall_clock_ms,
    },
    obs::EventKind,
    programs::{Limits, Policy},
    security::{Mode as SecurityMode, Policy as SecurityPolicy, Rule},
    tools::{Action, Status},
    transport::{
        TransportEvent,
        testing::{ScriptedTransport, Step},
    },
    triggers::Event,
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const NOW: u64 = 10_000_000;
const MS: u64 = 1_000;
const OCR_PROGRAM: u64 = 0x0c01;
const LISTENER_PROGRAM: u64 = 0x0c02;
const PEER_PROGRAM: u64 = 0x0c03;
const DEFAULT_TTL_MS: u64 = 5_000;

fn repo_path(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(relative)
}
fn fake_worker() -> PathBuf {
    repo_path("tools/local_ocr/fake_ocr_worker.py")
}
fn real_worker() -> PathBuf {
    repo_path("tools/local_ocr/ocr_worker.py")
}
fn python_program() -> std::ffi::OsString {
    std::env::var_os("HR_LOCAL_OCR_PYTHON").unwrap_or_else(|| "python".into())
}

fn fake_config(mode: &str, delay_ms: u64, refuse_code: &str) -> OcrConfig {
    OcrConfig::new(fake_worker())
        .python_program(python_program())
        .with_vram_budget_mib(1024)
        .with_timeouts_ms(15_000, 15_000)
        .with_extra_args([
            "--mode".to_owned(),
            mode.to_owned(),
            "--delay-ms".to_owned(),
            delay_ms.to_string(),
            "--refuse-code".to_owned(),
            refuse_code.to_owned(),
        ])
}

/// Append test-only flags to the fake worker command line.
fn fake_extra(mut config: OcrConfig, args: &[&str]) -> OcrConfig {
    config.extra_args.extend(args.iter().map(|arg| (*arg).to_owned()));
    config
}

fn unique_temp_path(tag: &str, ext: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("{tag}-{}-{nanos}.{ext}", std::process::id()))
}

/// OS-level liveness check used only by the cancellation test. None means the
/// check itself is unavailable on this platform, not that the process is gone.
fn process_is_alive(pid: u32) -> Option<bool> {
    #[cfg(windows)]
    {
        let output = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        Some(text.contains(&format!("\"{pid}\"")))
    }
    #[cfg(not(windows))]
    {
        Some(Path::new(&format!("/proc/{pid}")).exists())
    }
}

fn wait_process_gone(pid: u32) -> Option<bool> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match process_is_alive(pid) {
            Some(false) => return Some(false),
            None => return None,
            Some(true) if Instant::now() >= deadline => return Some(true),
            Some(true) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

fn open_policy() -> SecurityPolicy {
    let mut policy = SecurityPolicy::default();
    for rule in [Rule::TargetIdentity, Rule::HitTestMissing, Rule::HitTestFailed, Rule::UnidentifiedTarget] {
        policy.set(rule, SecurityMode::Off);
    }
    policy
}

fn small_scene() -> adapter::SceneInfo {
    let mut info = scene("https://example.com/app", 1, 1);
    info.viewport = adapter::Viewport { w: 64, h: 48, dpr: 1.0 };
    info
}

fn large_scene() -> adapter::SceneInfo {
    let mut info = scene("https://example.com/app", 1, 1);
    info.viewport = adapter::Viewport { w: 960, h: 540, dpr: 1.0 };
    info
}

fn canvas() -> Vec<u8> {
    let mut out = vec![0u8; 64 * 48 * 4];
    for pixel in out.chunks_exact_mut(4) {
        pixel.copy_from_slice(&[20, 40, 60, 255]);
    }
    out
}

fn paint(mut pixels: Vec<u8>, x: u32, y: u32, w: u32, h: u32, color: [u8; 4]) -> Vec<u8> {
    for yy in y..y + h {
        for xx in x..x + w {
            let at = ((yy * 64 + xx) * 4) as usize;
            pixels[at..at + 4].copy_from_slice(&color);
        }
    }
    pixels
}

fn solid_frame(w: u32, h: u32, color: [u8; 4]) -> Vec<u8> {
    let mut out = vec![0u8; (w as usize) * (h as usize) * 4];
    for pixel in out.chunks_exact_mut(4) {
        pixel.copy_from_slice(&color);
    }
    out
}

fn reply_sized(pixels: &[u8], w: u32, h: u32) -> CaptureReply {
    CaptureReply {
        frame: Frame { w, h, format: "raw".to_owned(), bytes: pixels.to_vec() },
        geometry: None,
        started_us: 0,
        finished_us: 0,
    }
}
fn reply(pixels: &[u8]) -> CaptureReply {
    reply_sized(pixels, 64, 48)
}

#[derive(Default)]
struct Trace {
    frames: Vec<(u64, u64)>,
    issued_ms: Vec<u64>,
    signals: Vec<(String, usize)>,
    signal_errors: Vec<String>,
    results: Vec<OcrResult>,
    expired: Vec<(String, u64)>,
    refusals: Vec<(String, u64)>,
    worker_ready: Option<Value>,
    cancelled: bool,
    /// Which bridge phase returned OcrError::Cancelled: spawn or recognize.
    cancel_phase: Option<String>,
}

fn local_failure_payload(code: &str, message: &str, generation: u64, expires_at_ms: u64) -> Value {
    // Diagnostic text can come from worker stderr. Keep the explicit fallback
    // prompt bounded and single-line; it never includes frame bytes.
    let message: String = message.chars().filter(|ch| !ch.is_control()).take(240).collect();
    json!({
        "kind": "ocr.failed",
        "operator": "local_ocr.easyocr",
        "code": code,
        "message": message,
        "generation": generation,
        "expires_at_ms": expires_at_ms,
        "cpu_fallback": false,
        "fallback": "explicit_cloud_only"
    })
}

fn emit_signal(ctx: &mut ProgramCtx, trace: &Arc<Mutex<Trace>>, name: &str, payload: Value) {
    match ctx.signal(name, payload) {
        Ok(delivered) => trace.lock().unwrap().signals.push((name.to_owned(), delivered)),
        Err(error) => trace.lock().unwrap().signal_errors.push(format!("{name}: {error:?}")),
    }
}

/// The real in-process OCR program: existing ProgramCtx -> independent bridge.
fn ocr_body(cfg: OcrConfig, ttl_ms: u64, stage: Arc<AtomicUsize>, trace: Arc<Mutex<Trace>>) -> Body {
    Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| -> Result<(), String> {
        let frame = ctx.change_frame().ok_or_else(|| "no authorized change frame".to_owned())?;
        trace.lock().unwrap().frames.push((frame.sequence, frame.captured_us));
        stage.store(1, Ordering::SeqCst);
        let issued_ms = wall_clock_ms();
        let expires_at_ms = issued_ms.saturating_add(ttl_ms);
        trace.lock().unwrap().issued_ms.push(issued_ms);
        let request_id = format!("ocr-{}", frame.sequence);
        let cancel = ctx.cancellation();
        let cancel_probe = || cancel.cancelled();
        let mut worker = match OcrWorker::spawn(cfg.clone(), Some(&cancel_probe)) {
            Ok(worker) => worker,
            Err(error) => {
                if error == OcrError::Cancelled {
                    let mut trace = trace.lock().unwrap();
                    trace.cancelled = true;
                    trace.cancel_phase = Some("spawn".to_owned());
                    stage.store(3, Ordering::SeqCst);
                    return Ok(());
                }
                let failure = local_failure_payload(error.code(), &error.message(), frame.sequence, expires_at_ms);
                emit_signal(ctx, &trace, "ocr.failed", failure);
                stage.store(3, Ordering::SeqCst);
                return Ok(());
            }
        };
        trace.lock().unwrap().worker_ready = Some(worker.ready().clone());
        let request = OcrRequest {
            request_id: &request_id,
            generation: frame.sequence,
            expires_at_ms,
            frame: OcrFrame { width: frame.width, height: frame.height, rgba: &frame.pixels },
        };
        let outcome = worker.recognize(&request, Some(&cancel_probe));
        // Normal completion shuts the worker down; cancelled/timed-out calls
        // have already killed it inside the bridge.
        drop(worker);
        stage.store(2, Ordering::SeqCst);
        match outcome {
            Ok(OcrOutcome::Recognized(result)) => {
                let payload = result.signal_payload();
                trace.lock().unwrap().results.push(result);
                // Signals are evidence-guarded by the Host: after the changed
                // frame expires or the scene generation moves this returns 0.
                emit_signal(ctx, &trace, "ocr.result", payload);
            }
            Ok(OcrOutcome::Expired { reason, generation, .. }) => {
                trace.lock().unwrap().expired.push((reason.clone(), generation));
                let failure = local_failure_payload("expired", &reason, generation, expires_at_ms);
                emit_signal(ctx, &trace, "ocr.failed", failure);
            }
            Ok(OcrOutcome::Refused { code, message, generation, .. }) => {
                trace.lock().unwrap().refusals.push((code.clone(), generation));
                let failure = local_failure_payload(&code, &message, generation, expires_at_ms);
                emit_signal(ctx, &trace, "ocr.failed", failure);
            }
            Err(OcrError::Cancelled) => {
                let mut trace = trace.lock().unwrap();
                trace.cancelled = true;
                trace.cancel_phase = Some("recognize".to_owned());
            }
            Err(error) => {
                trace.lock().unwrap().refusals.push((error.code().to_owned(), frame.sequence));
                let failure = local_failure_payload(error.code(), &error.message(), frame.sequence, expires_at_ms);
                emit_signal(ctx, &trace, "ocr.failed", failure);
            }
        }
        stage.store(3, Ordering::SeqCst);
        Ok(())
    }))
}

type SignalSink = Arc<Mutex<Vec<(Option<Handle>, Option<Value>)>>>;

fn listener_body(sink: SignalSink) -> Body {
    Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
        sink.lock().unwrap().push((ctx.sender(), ctx.args().cloned()));
        Ok(())
    }))
}

fn peer_body(peer_trace: Arc<Mutex<Vec<(i32, Status)>>>) -> Body {
    Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
        let status = ctx.act(Action::Click { x: 41, y: 8 }).map_err(|error| format!("{error:?}"))?;
        peer_trace.lock().unwrap().push((41, status));
        Ok(())
    }))
}

fn install(registry: &mut ProgramRegistry, id: u64, name: &str, body: Body) {
    let installed = registry.install(
        ProgramSpec::new(
            id,
            Limits {
                concurrency: 8.try_into().unwrap(),
                pending_per_trigger: 16.try_into().unwrap(),
                default: Policy::Ordered,
                rights: Rights::ALL,
            },
        )
        .entry(EntrySpec {
            name: name.to_owned(),
            access: Access::Concurrent(8.try_into().unwrap()),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body,
        }),
    );
    assert!(installed, "program {id} installs");
}

fn ocr_trigger(feed_id: u32, max_age_ms: u64) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.source.kind = SourceKind::FrameChange;
    c.source.frame_change = Some(FrameChangeSpec {
        feed: feed_id,
        settle_ms: 0,
        max_wait_ms: 600,
        cooldown_ms: 100,
        noise_filter: NoiseFilter::Standard,
    });
    c.target.kind = TargetKind::Program;
    c.target.program = Some(ProgramRef { id: OCR_PROGRAM, version: None, function: "ocr".to_owned() });
    c.inference.protocol = Protocol::Functions;
    c.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "Local OCR of the changed region.".to_owned(),
        ..BlockSpec::default()
    }];
    c.capture.feeds = vec![FeedSpec {
        id: feed_id,
        window: FeedWindow {
            latest: Some(LatestWindow { count: 1, max_age_ms }),
            ..FeedWindow::default()
        },
        formats: vec!["raw".to_owned()],
        scale: Scale::Device,
        ..FeedSpec::default()
    }];
    c.schedule.max_inflight = Some(1);
    c.context.follow = false;
    c.limits.max_fires = Some(100);
    c.limits.expires_at_us = Some(u64::MAX / 2);
    c.limits.budget.rpm_class = RpmClass::Shared;
    c.lifecycle.renew_mode = RenewMode::Auto;
    c
}

fn signal_program_trigger(program_id: u64, function: &str, signal: &str) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.source.kind = SourceKind::Signal;
    c.source.signal = Some(SignalSpec { name: signal.to_owned() });
    c.target.kind = TargetKind::Program;
    c.target.program = Some(ProgramRef { id: program_id, version: None, function: function.to_owned() });
    c.schedule.max_inflight = Some(1);
    c.limits.max_fires = Some(100);
    c.limits.expires_at_us = Some(u64::MAX / 2);
    c.limits.budget.rpm_class = RpmClass::Shared;
    c.lifecycle.renew_mode = RenewMode::Auto;
    c
}

fn external_program_trigger(program_id: u64, function: &str, channel: &str, ordered: bool) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.source.kind = SourceKind::External;
    c.source.external = Some(ExternalSpec { channel: channel.to_owned() });
    c.target.kind = TargetKind::Program;
    c.target.program = Some(ProgramRef { id: program_id, version: None, function: function.to_owned() });
    if ordered {
        c.target.policy = QueuePolicy::Ordered;
    }
    c.limits.max_fires = Some(100);
    c.limits.expires_at_us = Some(u64::MAX / 2);
    c.limits.budget.rpm_class = RpmClass::Shared;
    c.lifecycle.renew_mode = RenewMode::Auto;
    c
}

/// LLM Trigger used for the scripted management command and the explicit
/// cloud-fallback target. No network is opened: ScriptedTransport records it.
fn llm_base_trigger() -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.source.kind = SourceKind::External;
    c.source.external = Some(ExternalSpec { channel: "control".to_owned() });
    c.target.kind = TargetKind::Llm;
    c.target.program = None;
    c.inference.protocol = Protocol::Functions;
    c.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "Manage the local OCR watcher.".to_owned(),
        ..BlockSpec::default()
    }];
    c.schedule.max_inflight = Some(1);
    c.context.follow = false;
    c.limits.max_fires = Some(100);
    c.limits.expires_at_us = Some(u64::MAX / 2);
    c.limits.budget.rpm_class = RpmClass::Shared;
    c.lifecycle.renew_mode = RenewMode::Auto;
    c
}

fn cloud_fallback_trigger() -> TriggerConfig {
    let mut c = llm_base_trigger();
    c.source.kind = SourceKind::Signal;
    c.source.external = None;
    c.source.signal = Some(SignalSpec { name: "ocr.failed".to_owned() });
    c.capture.feeds.clear();
    c.input.blocks = vec![
        BlockSpec {
            kind: BlockKind::Text,
            text: "Local OCR failed. Decide an explicit next step from the structured failure only.".to_owned(),
            ..BlockSpec::default()
        },
        BlockSpec {
            kind: BlockKind::Program,
            source: Some("signal".to_owned()),
            ..BlockSpec::default()
        },
    ];
    c
}

fn management_scripts(commands: Vec<String>) -> ScriptedTransport {
    let scripts = commands
        .into_iter()
        .enumerate()
        .map(|(index, command)| {
            let args = serde_json::to_string(&json!({"cmd": command})).unwrap();
            vec![
                Step::Event(TransportEvent::FunctionArgsDone {
                    call_id: format!("lifecycle-{index}"),
                    name: "tg".to_owned(),
                    arguments: args,
                }),
                Step::Event(TransportEvent::Completed { usage: None }),
            ]
        })
        .collect();
    ScriptedTransport::new(scripts)
}

struct World {
    host: Host,
    device: Arc<RecordingDevice>,
    clock: Arc<ManualClock>,
    transport: ScriptedTransport,
}

impl World {
    fn before_scene_with(
        info: adapter::SceneInfo,
        replies: Vec<CaptureReply>,
        transport: Option<ScriptedTransport>,
        programs: ProgramRegistry,
        cfg: HostConfig,
    ) -> Self {
        let device = Arc::new(RecordingDevice::new(info));
        for reply in replies {
            device.script_capture(reply);
        }
        let clock = Arc::new(ManualClock::new(NOW));
        let transport = transport.unwrap_or_else(|| {
            ScriptedTransport::repeating(vec![
                Step::Event(TransportEvent::TextDelta("visible change noted".to_owned())),
                Step::Event(TransportEvent::Completed { usage: None }),
            ])
        });
        let mut deps = HostDeps::new(device.clone() as Arc<dyn adapter::Device>);
        deps.clock = clock.clone();
        deps.model = Some(Arc::new(transport.clone()));
        deps.programs = programs;
        let host = Host::new(cfg, deps);
        Self { host, device, clock, transport }
    }

    fn steps(&mut self, count: usize) {
        for _ in 0..count {
            let now = self.clock.advance(10 * MS);
            self.host.step(now);
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    fn advance_ms(&mut self, ms: u64) {
        self.steps((ms / 10) as usize);
    }
    fn wait_at_now_for(&mut self, limit: Duration, observed: impl Fn(&Self) -> bool) {
        let now = self.clock.now();
        let deadline = Instant::now() + limit;
        loop {
            self.host.step(now);
            if observed(self) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "condition did not settle at {now}: {:?}",
                self.host.change_watch_stats()
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    fn wait_at_now(&mut self, observed: impl Fn(&Self) -> bool) {
        self.wait_at_now_for(Duration::from_secs(10), observed);
    }
    fn changes(&self) -> Vec<Value> {
        self.host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter_map(|event| {
                if event.kind == EventKind::Other("frame.change".to_owned()) {
                    Some(event.data.clone())
                } else {
                    None
                }
            })
            .collect()
    }
}

fn world_small_with(
    replies: Vec<CaptureReply>,
    transport: Option<ScriptedTransport>,
    programs: ProgramRegistry,
    tools_enabled: bool,
    slots: usize,
) -> World {
    let mut cfg = HostConfig::default();
    cfg.tools.enabled = tools_enabled;
    cfg.security.policy = open_policy();
    cfg.concurrency.slots = slots;
    cfg.capture.change.sample_ms = 50;
    cfg.capture.change.timeout_ms = 250;
    cfg.capture.change.max_frame_bytes = 8 * 1024 * 1024;
    let mut world = World::before_scene_with(small_scene(), replies, transport, programs, cfg);
    world.advance_ms(50);
    world
}
fn world_small(replies: Vec<CaptureReply>, transport: Option<ScriptedTransport>, programs: ProgramRegistry) -> World {
    world_small_with(replies, transport, programs, false, 12)
}

fn advance_to_change(world: &mut World, count: u64) {
    for _ in 0..30 {
        world.clock.advance(50 * MS);
        world.wait_at_now(|w| {
            let stats = w.host.change_watch_stats();
            stats.requests == stats.replies
        });
        if world.host.change_watch_stats().emits == count {
            return;
        }
    }
    panic!("missing change {count}: {:?}", world.host.change_watch_stats());
}

fn base_and_changed() -> (Vec<u8>, Vec<u8>) {
    let changed = paint(canvas(), 8, 8, 12, 12, [240, 20, 20, 255]);
    (canvas(), changed)
}

fn refused_events(world: &World, source: Handle) -> Vec<hyperreactor_kernel::obs::ObsEvent> {
    world
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| {
            event.trigger == Some(source)
                && event.kind == EventKind::Other("intent.refused".to_owned())
        })
        .collect()
}

#[test]
fn local_ocr_result_reaches_signal_listener_with_structured_scope() {
    let (base, changed) = base_and_changed();
    let mut replies = vec![reply(&base); 4];
    replies.extend(vec![reply(&changed); 80]);
    let stage = Arc::new(AtomicUsize::new(0));
    let trace = Arc::new(Mutex::new(Trace::default()));
    let listener: SignalSink = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ProgramRegistry::new();
    install(&mut registry, OCR_PROGRAM, "ocr", ocr_body(fake_config("ok", 0, "cuda_oom"), DEFAULT_TTL_MS, stage.clone(), trace.clone()));
    install(&mut registry, LISTENER_PROGRAM, "listen", listener_body(listener.clone()));
    let mut world = world_small(replies, None, registry);
    let source = world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(ocr_trigger(1, 1000)), world.clock.now()).unwrap();
    let listener_handle = world
        .host
        .register(2, Ring::Reactor, Rights::ALL, Arc::new(signal_program_trigger(LISTENER_PROGRAM, "listen", "ocr.result")), world.clock.now())
        .unwrap();

    advance_to_change(&mut world, 1);
    world.wait_at_now(|_| stage.load(Ordering::SeqCst) == 3);
    world.wait_at_now(|w| !listener.lock().unwrap().is_empty() && w.host.rounds().is_empty() && !w.host.programs_busy());

    let changes = world.changes();
    assert_eq!(changes.len(), 1);
    let emitted_seq = changes[0]["frame_seq"].as_u64().unwrap();
    let trace = trace.lock().unwrap();
    assert_eq!(trace.signal_errors, Vec::<String>::new());
    assert_eq!(trace.signals, vec![("ocr.result".to_owned(), 1)]);
    assert_eq!(trace.frames.len(), 1);
    assert_eq!(trace.frames[0].0, emitted_seq);
    assert_eq!(trace.results.len(), 1);
    let result = &trace.results[0];
    assert_eq!(result.generation, emitted_seq);
    assert_eq!(result.expires_at_ms, trace.issued_ms[0] + DEFAULT_TTL_MS);
    assert!(result.completed_at_ms < result.expires_at_ms);
    assert_eq!((result.width, result.height), (64, 48));
    assert_eq!(result.memory.budget_mib, 1024);
    assert_eq!(result.regions.len(), 2);
    assert_eq!(result.regions[0].text, "frame 64x48");
    assert_eq!(result.regions[1].text, "保存更改");
    assert!(result.regions.iter().all(|region| region.bbox.len() == 4 && (0.0..=1.0).contains(&region.confidence)));
    let ready = trace.worker_ready.as_ref().expect("ready line captured");
    assert_eq!(ready["protocol"], 1);
    assert_eq!(ready["device"], "cuda:0");
    assert_eq!(ready["engine"], "easyocr");
    assert_eq!(ready["engine_version"], "fixture-fake");
    assert_eq!(ready["network"], "offline_downloads_disabled");
    assert_eq!(ready["vram"]["budget_mib"], 1024);

    let received = listener.lock().unwrap();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].0, Some(source));
    let payload = received[0].1.clone().expect("listener got the signal payload");
    assert_eq!(payload, result.signal_payload());
    let keys: BTreeSet<&str> = payload.as_object().unwrap().keys().map(String::as_str).collect();
    let expected: BTreeSet<&str> = ["kind", "operator", "generation", "expires_at_ms", "width", "height", "regions"].into_iter().collect();
    assert_eq!(keys, expected, "downstream sees only the scoped OCR schema");
    assert_eq!(payload["kind"], "ocr.result");
    assert_eq!(payload["operator"], "local_ocr.easyocr");
    assert_eq!(payload["generation"], emitted_seq);
    assert_eq!(payload["expires_at_ms"].as_u64().unwrap(), trace.issued_ms[0] + DEFAULT_TTL_MS);
    assert_eq!(payload["regions"][0]["text"], "frame 64x48");
    assert_eq!(payload["regions"][0]["bbox"].as_array().unwrap().len(), 4);
    let flat = payload.to_string().to_ascii_lowercase();
    for forbidden in ["data", "pixels", "rgba", "base64", "image", "request_id", "memory", "model_dir", "api_key", "credential"] {
        assert!(!flat.contains(&format!("\"{forbidden}\"")), "payload must not carry {forbidden}: {flat}");
    }
    drop(trace);
    assert!(world.transport.requests().is_empty(), "a local success must not call any cloud transport");
    assert_eq!(world.host.kernel().state(listener_handle).unwrap().fires(), 1);
}

#[test]
fn slow_ocr_reply_is_refused_when_change_evidence_expires() {
    let (base, changed) = base_and_changed();
    let mut replies = vec![reply(&base); 4];
    replies.extend(vec![reply(&changed); 80]);
    let stage = Arc::new(AtomicUsize::new(0));
    let trace = Arc::new(Mutex::new(Trace::default()));
    let listener: SignalSink = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ProgramRegistry::new();
    // The worker answers after 250 ms real time; the frame is only good for 300 ms host time.
    install(&mut registry, OCR_PROGRAM, "ocr", ocr_body(fake_config("ok", 250, "cuda_oom"), DEFAULT_TTL_MS, stage.clone(), trace.clone()));
    install(&mut registry, LISTENER_PROGRAM, "listen", listener_body(listener.clone()));
    let mut world = world_small(replies, None, registry);
    let source = world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(ocr_trigger(1, 300)), world.clock.now()).unwrap();
    let listener_handle = world
        .host
        .register(2, Ring::Reactor, Rights::ALL, Arc::new(signal_program_trigger(LISTENER_PROGRAM, "listen", "ocr.result")), world.clock.now())
        .unwrap();

    advance_to_change(&mut world, 1);
    world.wait_at_now(|_| stage.load(Ordering::SeqCst) == 1);
    // The OCR worker is still running. Let the changed-frame evidence expire.
    let expired_now = world.clock.advance(350 * MS);
    world.host.step(expired_now);
    world.wait_at_now(|_| stage.load(Ordering::SeqCst) == 3);
    world.wait_at_now(|w| w.host.rounds().is_empty() && !w.host.programs_busy());

    let trace = trace.lock().unwrap();
    assert_eq!(trace.results.len(), 1, "the fake worker did answer");
    assert_eq!(trace.signals, vec![("ocr.result".to_owned(), 0)], "the host refused the stale signal");
    assert!(trace.signal_errors.is_empty());
    assert!(listener.lock().unwrap().is_empty(), "the downstream listener never started");
    assert_eq!(world.host.kernel().state(listener_handle).unwrap().fires(), 0);
    let refused = refused_events(&world, source);
    assert_eq!(refused.len(), 1, "one refusal, no retry: {refused:?}");
    assert_eq!(refused[0].data["op"], "signal");
    assert_eq!(refused[0].data["reason"], "stale_frame_evidence");
}

#[test]
fn ocr_result_from_a_superseded_scene_generation_is_refused() {
    let (base, changed) = base_and_changed();
    let mut replies = vec![reply(&base); 4];
    replies.extend(vec![reply(&changed); 120]);
    let stage = Arc::new(AtomicUsize::new(0));
    let trace = Arc::new(Mutex::new(Trace::default()));
    let listener: SignalSink = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ProgramRegistry::new();
    install(&mut registry, OCR_PROGRAM, "ocr", ocr_body(fake_config("ok", 250, "cuda_oom"), DEFAULT_TTL_MS, stage.clone(), trace.clone()));
    install(&mut registry, LISTENER_PROGRAM, "listen", listener_body(listener.clone()));
    let mut world = world_small(replies, None, registry);
    let source = world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(ocr_trigger(1, 1000)), world.clock.now()).unwrap();
    let listener_handle = world
        .host
        .register(2, Ring::Reactor, Rights::ALL, Arc::new(signal_program_trigger(LISTENER_PROGRAM, "listen", "ocr.result")), world.clock.now())
        .unwrap();

    advance_to_change(&mut world, 1);
    world.wait_at_now(|_| stage.load(Ordering::SeqCst) == 1);
    let old_generation = world.host.scene().generation;
    let old_epoch = world.host.scene().epoch;
    // While OCR is in flight, the device reports a new scene identity.
    world.device.push(DeviceMessage::Event(adapter::Event {
        kind: adapter::EventKind::Scene,
        epoch: Some(old_epoch + 1),
        revision: Some(2),
        data: json!({"type": "event", "kind": "scene", "url": "https://example.com/scene-two"}),
    }));
    world.wait_at_now(|w| w.host.scene().generation > old_generation);
    assert_eq!(world.host.scene().epoch, old_epoch + 1);
    world.wait_at_now(|_| stage.load(Ordering::SeqCst) == 3);
    world.wait_at_now(|w| w.host.rounds().is_empty() && !w.host.programs_busy());

    let trace = trace.lock().unwrap();
    assert_eq!(trace.results.len(), 1, "the old-generation result was computed but cannot commit");
    assert_eq!(trace.signals, vec![("ocr.result".to_owned(), 0)]);
    assert!(trace.signal_errors.is_empty());
    assert!(listener.lock().unwrap().is_empty());
    assert_eq!(world.host.kernel().state(listener_handle).unwrap().fires(), 0);
    let refused = refused_events(&world, source);
    let stale: Vec<_> = refused.iter().filter(|event| event.data["reason"] == json!("stale_frame_evidence")).collect();
    assert_eq!(stale.len(), 1, "old scene generation is refused at commit: {refused:?}");
    assert_eq!(stale[0].data["op"], "signal");
}

#[test]
fn revoking_signal_mid_flight_blocks_the_ocr_result_at_commit() {
    let (base, changed) = base_and_changed();
    let mut replies = vec![reply(&base); 4];
    replies.extend(vec![reply(&changed); 80]);
    let stage = Arc::new(AtomicUsize::new(0));
    let trace = Arc::new(Mutex::new(Trace::default()));
    let listener: SignalSink = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ProgramRegistry::new();
    install(&mut registry, OCR_PROGRAM, "ocr", ocr_body(fake_config("ok", 250, "cuda_oom"), DEFAULT_TTL_MS, stage.clone(), trace.clone()));
    install(&mut registry, LISTENER_PROGRAM, "listen", listener_body(listener.clone()));
    let mut world = world_small(replies, None, registry);
    let source = world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(ocr_trigger(1, 1000)), world.clock.now()).unwrap();
    let listener_handle = world
        .host
        .register(2, Ring::Reactor, Rights::ALL, Arc::new(signal_program_trigger(LISTENER_PROGRAM, "listen", "ocr.result")), world.clock.now())
        .unwrap();

    advance_to_change(&mut world, 1);
    world.wait_at_now(|_| stage.load(Ordering::SeqCst) == 1);
    assert!(world.host.kernel_mut().revoke(None, source, Rights::SIGNAL, |_, _, _| true), "revoke SIGNAL mid-flight");
    assert!(!world.host.kernel().permits(source, Rights::SIGNAL));
    assert!(world.host.kernel().permits(source, Rights::RUN), "only the output grant was revoked");
    world.wait_at_now(|_| stage.load(Ordering::SeqCst) == 3);
    world.wait_at_now(|w| w.host.rounds().is_empty() && !w.host.programs_busy());

    let trace = trace.lock().unwrap();
    assert_eq!(trace.results.len(), 1, "OCR ran, but its result may not be delivered");
    assert_eq!(trace.signals, vec![("ocr.result".to_owned(), 0)]);
    assert!(trace.signal_errors.is_empty());
    assert!(listener.lock().unwrap().is_empty(), "revoked commit never woke the listener");
    assert_eq!(world.host.kernel().state(listener_handle).unwrap().fires(), 0);
}

#[test]
fn high_priority_management_cancels_the_slow_ocr_worker_while_an_ordered_peer_commits() {
    let (base, changed) = base_and_changed();
    let mut replies = vec![reply(&base); 4];
    replies.extend(vec![reply(&changed); 80]);
    let stage = Arc::new(AtomicUsize::new(0));
    let trace = Arc::new(Mutex::new(Trace::default()));
    let listener: SignalSink = Arc::new(Mutex::new(Vec::new()));
    let peer_trace = Arc::new(Mutex::new(Vec::<(i32, Status)>::new()));
    let mut registry = ProgramRegistry::new();
    let marker_path = unique_temp_path("hr-local-ocr-cancel-marker", "json");
    let _ = std::fs::remove_file(&marker_path);
    // The fake worker writes the marker (including its PID) only after it has
    // read and validated the recognize request, immediately before sleeping
    // five seconds. The test waits for this marker, so cancellation genuinely
    // hits a ready worker that is already inside recognize/inference sleep.
    let cancel_cfg = fake_extra(
        fake_config("ok", 5_000, "cuda_oom"),
        &["--start-marker", marker_path.to_str().unwrap()],
    );
    install(&mut registry, OCR_PROGRAM, "ocr", ocr_body(cancel_cfg, DEFAULT_TTL_MS, stage.clone(), trace.clone()));
    install(&mut registry, LISTENER_PROGRAM, "listen", listener_body(listener.clone()));
    install(&mut registry, PEER_PROGRAM, "peer", peer_body(peer_trace.clone()));
    let transport = management_scripts(vec!["revoke T1 run".to_owned()]);
    let mut world = world_small_with(replies, Some(transport), registry, true, 12);

    // Slot 0 is alias T1 used by the scripted management command.
    let source = world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(ocr_trigger(1, 1000)), world.clock.now()).unwrap();
    let mut manager_cfg = llm_base_trigger();
    manager_cfg.schedule.priority = 250;
    let manager = world.host.register(3, Ring::System, Rights::ALL, Arc::new(manager_cfg), world.clock.now()).unwrap();
    let peer = world
        .host
        .register(1, Ring::Reactor, Rights::ALL, Arc::new(external_program_trigger(PEER_PROGRAM, "peer", "control", true)), world.clock.now())
        .unwrap();
    let listener_handle = world
        .host
        .register(2, Ring::Reactor, Rights::ALL, Arc::new(signal_program_trigger(LISTENER_PROGRAM, "listen", "ocr.result")), world.clock.now())
        .unwrap();
    for right in ["run", "stop", "hid", "signal"] {
        world.host.allow_root(manager, source, right).unwrap();
    }

    advance_to_change(&mut world, 1);
    world.wait_at_now(|_| stage.load(Ordering::SeqCst) == 1);
    let first = world.host.rounds().iter().find(|round| round.source == source).expect("OCR round is active").id.get();
    world.wait_at_now_for(Duration::from_secs(15), |_| {
        marker_path.exists() && trace.lock().unwrap().worker_ready.is_some()
    });
    let marker: Value = serde_json::from_slice(&std::fs::read(&marker_path).expect("fake worker start marker readable"))
        .expect("fake worker start marker is JSON");
    let marker_pid = u32::try_from(marker["pid"].as_u64().expect("marker has numeric pid")).expect("pid fits u32");
    let frame_seq = trace.lock().unwrap().frames[0].0;
    assert_eq!(marker["request_id"].as_str(), Some(format!("ocr-{frame_seq}").as_str()));
    assert_eq!(marker["generation"].as_u64(), Some(frame_seq));
    assert_eq!(marker["delay_ms"].as_u64(), Some(5_000));
    assert_eq!(marker["mode"].as_str(), Some("ok"));
    let marker_ms = marker["started_at_ms"].as_u64().expect("marker has started_at_ms");
    assert!(wall_clock_ms() < marker_ms + 5_000, "cancel decision happens while the 5 s sleep is still pending");
    assert_eq!(stage.load(Ordering::SeqCst), 1, "program is still inside recognize waiting for the sleeping worker");
    assert_eq!(trace.lock().unwrap().cancel_phase, None, "no cancellation was consumed during spawn/handshake");
    {
        let ready = trace.lock().unwrap().worker_ready.clone().expect("worker ready line captured before recognize");
        assert_eq!(ready["engine"], "easyocr");
        assert_eq!(ready["device"], "cuda:0");
        assert_eq!(ready["vram"]["budget_mib"], 1024);
    }
    assert_eq!(process_is_alive(marker_pid), Some(true), "the fake worker PID {marker_pid} is alive and sleeping before cancellation");
    assert!(world.device.acts().is_empty());
    let cursor = world.host.bus().snapshot(0).last().unwrap().seq;
    let started = Instant::now();
    let delivered = world.host.deliver(Event::ExternalChannel { channel: "control".to_owned() }, world.clock.now());
    assert_eq!(delivered, 2, "manager and ordered peer are both emitted");
    let fired: Vec<_> = world
        .host
        .bus()
        .snapshot(cursor)
        .into_iter()
        .filter(|event| event.kind == EventKind::TriggerFired)
        .map(|event| event.trigger)
        .collect();
    assert_eq!(fired, vec![Some(manager), Some(peer)], "priority outranks slot order");
    world.wait_at_now_for(Duration::from_secs(5), |w| {
        stage.load(Ordering::SeqCst) == 3 && w.host.kernel().state(peer).unwrap().inflight() == 0
    });
    let cancel_elapsed = started.elapsed();
    assert!(
        cancel_elapsed < Duration::from_secs(2),
        "cancellation must kill the sleeping in-flight OCR worker far sooner than its 5 s sleep, took {cancel_elapsed:?}"
    );
    world.wait_at_now(|w| w.host.rounds().is_empty() && !w.host.programs_busy());
    let pid_gone = wait_process_gone(marker_pid);
    assert_eq!(pid_gone, Some(false), "worker PID {marker_pid} must have exited after cancellation");
    eprintln!(
        "high_priority_cancel: worker pid {marker_pid} was ready and sleeping; manager revoke settled in {cancel_elapsed:?}; pid_alive_after={pid_gone:?}"
    );

    let trace = trace.lock().unwrap();
    assert!(trace.worker_ready.is_some(), "the child completed its ready handshake before the control event");
    assert!(trace.cancelled, "ProgramCtx cancellation reached the bridge while OCR was in flight");
    assert_eq!(trace.cancel_phase.as_deref(), Some("recognize"), "cancellation came from the in-flight recognize, not spawn/handshake");
    assert!(trace.results.is_empty(), "no late OCR result exists");
    assert!(trace.signals.is_empty(), "no OCR result signal was attempted after cancellation");
    assert!(listener.lock().unwrap().is_empty());
    assert_eq!(world.host.kernel().state(listener_handle).unwrap().fires(), 0);
    assert_eq!(*peer_trace.lock().unwrap(), vec![(41, Status::Success)]);
    assert_eq!(world.device.acts().iter().map(|act| act.at.unwrap().x).collect::<Vec<_>>(), vec![41.0]);
    let events = world.host.bus().snapshot(0);
    let cancelled: Vec<_> = events
        .iter()
        .filter(|event| event.kind == EventKind::ProgramCancelled && event.trigger == Some(source))
        .map(|event| event.round)
        .collect();
    assert_eq!(cancelled, vec![Some(first)], "the slow OCR round reports ProgramCancelled");
    assert!(events.iter().any(|event| event.kind == EventKind::RoundAborted && event.round == Some(first)));
    let _ = std::fs::remove_file(&marker_path);
}

#[test]
fn local_ocr_failure_escalates_explicitly_to_a_cloud_fallback_only_when_configured() {
    // (b) A fallback LLM Trigger subscribes to the explicit ocr.failed signal.
    let (base, changed) = base_and_changed();
    let mut replies = vec![reply(&base); 4];
    replies.extend(vec![reply(&changed); 80]);
    let stage = Arc::new(AtomicUsize::new(0));
    let trace = Arc::new(Mutex::new(Trace::default()));
    let mut registry = ProgramRegistry::new();
    install(&mut registry, OCR_PROGRAM, "ocr", ocr_body(fake_config("refuse", 0, "cuda_oom"), DEFAULT_TTL_MS, stage.clone(), trace.clone()));
    let mut world = world_small(replies, None, registry);
    let _source = world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(ocr_trigger(1, 1000)), world.clock.now()).unwrap();
    let fallback = world.host.register(2, Ring::Reactor, Rights::ALL, Arc::new(cloud_fallback_trigger()), world.clock.now()).unwrap();

    advance_to_change(&mut world, 1);
    world.wait_at_now(|_| stage.load(Ordering::SeqCst) == 3);
    world.wait_at_now_for(Duration::from_secs(5), |w| w.transport.requests().len() == 1 && w.host.rounds().is_empty() && !w.host.programs_busy());

    let trace_snapshot = trace.lock().unwrap();
    assert_eq!(trace_snapshot.refusals, vec![("cuda_oom".to_owned(), trace_snapshot.frames[0].0)]);
    assert_eq!(trace_snapshot.signals, vec![("ocr.failed".to_owned(), 1)]);
    assert!(trace_snapshot.results.is_empty());
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 1, "exactly one cloud request, explicitly triggered by ocr.failed");
    let request_text = serde_json::to_string(&json!({
        "model": &requests[0].model,
        "provider": &requests[0].provider,
        "input": &requests[0].input,
        "tools": &requests[0].tools,
        "instructions": &requests[0].instructions,
    })).unwrap();
    assert!(request_text.contains("cuda_oom"), "fallback sees the typed local failure: {request_text}");
    assert!(request_text.contains("Local OCR failed"));
    assert!(request_text.contains("cpu_fallback") && request_text.contains("explicit_cloud_only"),
            "fallback prompt carries the explicit, non-CPU failure marker: {request_text}");
    for forbidden in ["input_image", "image_url", "base64", "iVBOR", "rgba8", "data:image"] {
        assert!(!request_text.contains(forbidden), "fallback payload must not leak raw frame bytes: {forbidden}");
    }
    assert_eq!(world.host.kernel().state(fallback).unwrap().fires(), 1);

    // (c) Without a configured fallback trigger, failure is terminal: no
    // hidden transport call, no CPU retry, no fabricated text result.
    let (base, changed) = base_and_changed();
    let mut replies = vec![reply(&base); 4];
    replies.extend(vec![reply(&changed); 80]);
    let stage = Arc::new(AtomicUsize::new(0));
    let trace = Arc::new(Mutex::new(Trace::default()));
    let mut registry = ProgramRegistry::new();
    install(&mut registry, OCR_PROGRAM, "ocr", ocr_body(fake_config("refuse", 0, "cuda_oom"), DEFAULT_TTL_MS, stage.clone(), trace.clone()));
    let mut world = world_small(replies, None, registry);
    world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(ocr_trigger(1, 1000)), world.clock.now()).unwrap();
    advance_to_change(&mut world, 1);
    world.wait_at_now(|_| stage.load(Ordering::SeqCst) == 3);
    world.wait_at_now(|w| w.host.rounds().is_empty() && !w.host.programs_busy());
    let trace = trace.lock().unwrap();
    assert_eq!(trace.signals, vec![("ocr.failed".to_owned(), 0)], "no subscriber, no hidden fallback");
    assert!(trace.results.is_empty());
    drop(trace);
    assert!(world.transport.requests().is_empty(), "no configured fallback means zero cloud calls");
}

#[test]
fn bridge_maps_explicit_startup_refusals_to_typed_errors() {
    for (code, resource_refusal) in [
        ("cuda_unavailable", true),
        ("vram_insufficient", true),
        ("vram_budget_exceeded", true),
        ("cuda_oom", true),
        ("model_missing", false),
    ] {
        let config = OcrConfig::new(fake_worker())
            .python_program(python_program())
            .with_timeouts_ms(10_000, 10_000)
            .with_extra_args(["--startup-refuse-code".to_owned(), code.to_owned()]);
        let error = match OcrWorker::spawn(config, None) {
            Ok(_) => panic!("fake worker {code} must be refused"),
            Err(error) => error,
        };
        assert_eq!(error.code(), code);
        assert_eq!(error.is_resource_refusal(), resource_refusal, "resource-refusal classification for {code}");
        assert!(!error.message().is_empty());
    }
}

#[test]
fn bridge_pre_rejects_expired_requests_before_touching_the_worker() {
    let config = fake_config("ok", 0, "cuda_oom");
    let mut worker = match OcrWorker::spawn(config, None) {
        Ok(worker) => worker,
        Err(error) => panic!("fake worker did not start: {error:?}"),
    };
    let pixels = vec![0u8; 64 * 48 * 4];
    let expired = wall_clock_ms().saturating_sub(1);
    let request = OcrRequest {
        request_id: "already-late",
        generation: 9,
        expires_at_ms: expired,
        frame: OcrFrame { width: 64, height: 48, rgba: &pixels },
    };
    let outcome = worker.recognize(&request, None).expect("an expired request is an outcome, not an inference");
    match outcome {
        OcrOutcome::Expired { generation, reason, .. } => {
            assert_eq!(generation, 9);
            assert_eq!(reason, "expired_before_dispatch");
        }
        other => panic!("expired request was not refused: {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Real-GPU evidence tests. Ignored by default because they need CUDA + EasyOCR.
// ---------------------------------------------------------------------------

fn write_synthetic_fixture() -> (Vec<u8>, Value) {
    let out_dir = std::env::temp_dir().join(format!("hr-local-ocr-fixture-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&out_dir);
    let status = Command::new(python_program())
        .arg(repo_path("tools/local_ocr/make_fixture.py"))
        .arg("--out")
        .arg(&out_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("python make_fixture.py starts");
    assert!(status.success(), "make_fixture.py must succeed");
    let rgba = std::fs::read(out_dir.join("synthetic_ui.rgba8")).expect("synthetic RGBA8 fixture exists");
    let truth: Value = serde_json::from_slice(&std::fs::read(out_dir.join("synthetic_ui.truth.json")).unwrap()).unwrap();
    let _ = std::fs::remove_dir_all(&out_dir);
    (rgba, truth)
}

#[test]
#[ignore = "needs local CUDA GPU, EasyOCR 1.7.2 + cached ~/.EasyOCR/model, Pillow and Python 3.14"]
fn real_gpu_ocr_delivers_structured_result_for_synthetic_change_frame() {
    let (screenshot, truth) = write_synthetic_fixture();
    assert_eq!(screenshot.len(), 960 * 540 * 4);
    let baseline = solid_frame(960, 540, [245, 247, 250, 255]);
    let mut replies = vec![reply_sized(&baseline, 960, 540); 4];
    replies.extend(vec![reply_sized(&screenshot, 960, 540); 120]);

    let stage = Arc::new(AtomicUsize::new(0));
    let trace = Arc::new(Mutex::new(Trace::default()));
    let listener: SignalSink = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ProgramRegistry::new();
    let real_cfg = OcrConfig::new(real_worker())
        .python_program(python_program())
        .with_vram_budget_mib(1024)
        .with_timeouts_ms(60_000, 30_000);
    // Cold Python + torch import plus model load can take several seconds on a
    // busy laptop; give the healthy-path fixture a 60 s wall-clock validity and
    // matching host frame age so a scheduling stall is not misread as OCR truth.
    install(&mut registry, OCR_PROGRAM, "ocr", ocr_body(real_cfg, 60_000, stage.clone(), trace.clone()));
    install(&mut registry, LISTENER_PROGRAM, "listen", listener_body(listener.clone()));

    let mut cfg = HostConfig::default();
    cfg.tools.enabled = false;
    cfg.security.policy = open_policy();
    cfg.concurrency.slots = 12;
    cfg.capture.change.sample_ms = 50;
    cfg.capture.change.timeout_ms = 250;
    cfg.capture.change.max_frame_bytes = 32 * 1024 * 1024;
    let mut world = World::before_scene_with(large_scene(), replies, None, registry, cfg);
    world.advance_ms(50);
    let source = world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(ocr_trigger(1, 60_000)), world.clock.now()).unwrap();
    let listener_handle = world
        .host
        .register(2, Ring::Reactor, Rights::ALL, Arc::new(signal_program_trigger(LISTENER_PROGRAM, "listen", "ocr.result")), world.clock.now())
        .unwrap();

    advance_to_change(&mut world, 1);
    world.wait_at_now_for(Duration::from_secs(120), |_| stage.load(Ordering::SeqCst) == 3);
    world.wait_at_now_for(Duration::from_secs(10), |w| !listener.lock().unwrap().is_empty() && w.host.rounds().is_empty() && !w.host.programs_busy());

    let changes = world.changes();
    assert_eq!(changes.len(), 1);
    let emitted_seq = changes[0]["frame_seq"].as_u64().unwrap();
    let trace = trace.lock().unwrap();
    assert!(trace.signal_errors.is_empty(), "{:?}", trace.signal_errors);
    let ready = trace.worker_ready.as_ref().expect("real worker ready line");
    assert_eq!(ready["engine"], "easyocr");
    assert_eq!(ready["device"], "cuda:0");
    assert_eq!(ready["vram"]["budget_mib"], 1024);
    assert!(ready["vram"]["free_mib_before_load"].as_f64().unwrap() >= 1024.0);
    assert_eq!(trace.signals, vec![("ocr.result".to_owned(), 1)]);

    let result = &trace.results[0];
    assert_eq!(result.generation, emitted_seq);
    assert_eq!(result.expires_at_ms, trace.issued_ms[0] + 60_000);
    assert!(result.completed_at_ms < result.expires_at_ms);
    assert_eq!((result.width, result.height), (960, 540));
    assert!(result.memory.peak_allocated_mib > 0.0 && result.memory.peak_allocated_mib <= 1024.0, "{:?}", result.memory);
    assert!(result.memory.reserved_mib <= 1024.0, "{:?}", result.memory);

    let expected: BTreeSet<String> = truth["texts"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_owned()).collect();
    let observed: BTreeSet<String> = result.regions.iter().map(|region| region.text.clone()).collect();
    assert_eq!(observed, expected, "real EasyOCR CUDA output on the synthetic UI fixture");
    assert_eq!(result.regions.len(), 5);
    for region in &result.regions {
        assert!(region.confidence >= 0.5 && region.confidence <= 1.0, "low confidence: {region:?}");
        assert_eq!(region.bbox.len(), 4);
        for [x, y] in &region.bbox {
            assert!(*x >= 0.0 && *x <= 960.0 && *y >= 0.0 && *y <= 540.0, "bbox outside the frame: {region:?}");
        }
    }
    let received = listener.lock().unwrap();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].0, Some(source));
    assert_eq!(received[0].1.as_ref().unwrap(), &result.signal_payload());
    assert_eq!(world.host.kernel().state(listener_handle).unwrap().fires(), 1);
    drop(trace);
    assert!(world.transport.requests().is_empty(), "no cloud call for a local success");
}

#[test]
#[ignore = "needs local CUDA GPU, EasyOCR 1.7.2 + cached ~/.EasyOCR/model and Python 3.14"]
fn real_gpu_worker_refuses_oom_and_insufficient_vram_explicitly_without_cpu_fallback() {
    // 64 MiB is below what loading the cached EasyOCR models needs: the real
    // worker must surface its CUDA OOM as cuda_oom instead of switching to CPU.
    let tiny = OcrConfig::new(real_worker())
        .python_program(python_program())
        .with_vram_budget_mib(64)
        .with_timeouts_ms(60_000, 30_000);
    let oom = match OcrWorker::spawn(tiny, None) {
        Ok(_) => panic!("64 MiB VRAM budget must not silently succeed"),
        Err(error) => error,
    };
    assert_eq!(oom.code(), "cuda_oom", "real worker refusal: {oom:?}");
    assert!(oom.is_resource_refusal());
    assert!(oom.message().contains("out of memory"), "{}", oom.message());

    // A budget larger than free VRAM is refused before loading any model.
    let too_large = OcrConfig::new(real_worker())
        .python_program(python_program())
        .with_vram_budget_mib(1_000_000)
        .with_timeouts_ms(30_000, 30_000);
    let insufficient = match OcrWorker::spawn(too_large, None) {
        Ok(_) => panic!("a budget larger than free VRAM must be refused before loading"),
        Err(error) => error,
    };
    assert_eq!(insufficient.code(), "vram_insufficient", "real worker refusal: {insufficient:?}");
    assert!(insufficient.is_resource_refusal());
}
