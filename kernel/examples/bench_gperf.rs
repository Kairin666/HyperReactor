//! Reproducible local performance pilot harness (measure only; no product optimization).
//!
//! Usage:
//!   cargo run --example bench_gperf -- --config T1 --count 100 --warmup 16 --verify \
//!       --raw gperf-T1.jsonl --summary gperf-T1.summary.json --meta gperf-T1.meta.json
//!   cargo run --example bench_gperf -- --summarize gperf-T1.jsonl gperf-T1-b.jsonl
//!
//! The harness drives the public Host::deliver -> Host::step -> HttpTransport
//! -> recording HttpBackend path, reuses perf::prepared_images for the fixed
//! eight-image input, and never classifies a request by its body length.
//! Classes are assigned from the trigger handle and from a unique text marker
//! placed in that trigger's prompt; the body's class is only a cross-check.
//!
//! T_local_finish = real monotonic time when the synchronous obs::EventObserver
//! sees that round's round.finished / round.aborted event, minus the real
//! monotonic time just before that leg's Host::deliver call. T_ser =
//! Recorder.open's real time (body fully materialized and handed to backend)
//! minus the same start. T_quiescent = first observed time after the terminal
//! event when Host rounds are empty, the device bridge has no outstanding
//! request, the transport has no admitted worker and no busy lane, and the
//! archive has made every write visible, minus the same start. One deadline
//! (--timeout-ms, shared with the terminal wait) bounds all waiting. After a
//! host step, quiescence calls HttpTransport::wait_quiescent(remaining) and
//! ArchiveHost::await_writes(remaining) directly, then rechecks the full
//! predicate; only residual Host/device state uses StopHandle::wait. No fixed
//! sleep or 100 ms polling bound is used. A timeout is recorded as
//! quiescent=false and quiescence_timeout=true, keeps the sample, and makes
//! the process exit 1. Wait durations/types are recorded in quiescence_waits
//! and are never substituted for T_ser/T_local_finish.
//!
//! Observer modes: --observer-mode auto (default) resolves to lean for timing
//! runs and full when --events or --stage-probe is requested. Lean timing
//! returns irrelevant events before any clock read/mutex and keeps no EventLog;
//! full records every event for diagnostics, so never mix modes. Sample v2
//! adds prep_us / prep_inclusive_finish_us / iteration_cycle_us (force_miss
//! staging stays visible), T5 pair_arrival_offset_us / pair_complete_us,
//! first_token_us / first_action_us / ttfa_us (observer/kernel anchors, null
//! for the DONE_SSE no-action backend and never inferred), cache_expectation,
//! and per-class coverage/failure flags. Any non-completed outcome (aborted,
//! deliver_refused, timeout, unfinished), missing required metric, verify or
//! strict cache expectation mismatch makes the process and summary fail; raw
//! rows remain in the denominator. T_local_finish is the primary local
//! completion proxy, not first action or Provider TTFA.
//!
//! This is a pilot/diagnostic tool, not proof of G-Perf-1/2 acceptance. It does
//! not use a GPU, cloud, network or real model, and it does not claim P99<1ms.
#![recursion_limit = "256"]
use hyperreactor_kernel::{
    Handle, Rights, Ring,
    contract::config::Protocol,
    host::{
        Clock, Host, HostDeps, StopHandle,
        assembly::PreparedImage,
        config::HostConfig,
        testing::perf::{self, Probe, TimedDevice},
    },
    obs::{EventBus, EventKind, ObsEvent, TriggerRef, bus::EventObserver},
    transport::{
        HttpBackend, HttpFailure, HttpRequest, HttpTransport, ModelCapabilities, ModelRoute,
        ModelRouter, ModelTransport, ProviderConfig,
    },
    triggers::Event,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    fs::File,
    io::{BufRead, BufReader, BufWriter, Read, Write},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const DONE_SSE: &[u8] = b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":12,\"output_tokens\":0}}}\n\n";
const DEFAULT_TIMEOUT_MS: u64 = 15_000;

struct Timer(Arc<Probe>);
impl Clock for Timer {
    fn now_us(&self) -> u64 {
        self.0.now_us()
    }
}

#[cfg(test)]
mod quiescence_wait_tests {
    use super::QuiescenceWaits;

    #[test]
    fn records_wait_kinds_totals_and_order() {
        let mut waits = QuiescenceWaits::default();
        waits.record_transport(12, true);
        waits.record_archive(3, false);
        waits.record_host_stop(5);
        assert_eq!(waits.total_us, 20);
        assert_eq!(waits.transport_idle_us, 12);
        assert_eq!(waits.archive_visible_us, 3);
        assert_eq!(waits.host_stop_us, 5);
        assert_eq!(
            (
                waits.transport_calls,
                waits.archive_calls,
                waits.host_stop_calls
            ),
            (1, 1, 1)
        );
        assert_eq!(waits.transport_last_returned, Some(true));
        assert_eq!(waits.archive_last_returned, Some(false));
        assert_eq!(
            waits.sequence,
            vec!["transport_idle", "archive_visible", "host_stop"]
        );
    }

    #[test]
    fn default_ledger_is_empty_for_old_raw_json() {
        let waits: QuiescenceWaits = serde_json::from_str("{}").unwrap();
        assert_eq!(waits.total_us, 0);
        assert_eq!(waits.transport_calls, 0);
        assert!(waits.sequence.is_empty());
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConfigId {
    T0,
    T1,
    T2,
    T3,
    T5Hit,
    T5Miss,
}

impl ConfigId {
    fn parse(text: &str) -> Option<Self> {
        match text.to_ascii_uppercase().replace(['-', '_'], "").as_str() {
            "T0" => Some(Self::T0),
            "T1" => Some(Self::T1),
            "T2" => Some(Self::T2),
            "T3" => Some(Self::T3),
            "T5" | "T5HIT" => Some(Self::T5Hit),
            "T5MISS" => Some(Self::T5Miss),
            _ => None,
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::T0 => "T0",
            Self::T1 => "T1",
            Self::T2 => "T2",
            Self::T3 => "T3",
            Self::T5Hit => "T5-hit",
            Self::T5Miss => "T5-miss",
        }
    }
    fn images(self) -> usize {
        match self {
            Self::T0 => 0,
            _ => 8,
        }
    }
    fn paired(self) -> bool {
        matches!(self, Self::T5Hit | Self::T5Miss)
    }
    fn force_miss(self) -> bool {
        matches!(self, Self::T2 | Self::T5Miss)
    }
    fn default_warmup(self) -> usize {
        match self {
            Self::T1 | Self::T5Hit => 16,
            _ => 0,
        }
    }
    fn primary_class(self) -> &'static str {
        if self.images() == 0 { "light" } else { "heavy" }
    }
    fn cache_eligible(self) -> bool {
        self.images() > 0
    }
    fn expects_hit(self) -> bool {
        matches!(self, Self::T1 | Self::T5Hit)
    }
    fn expects_miss(self) -> bool {
        matches!(self, Self::T2 | Self::T5Miss)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ObserverMode {
    Auto,
    Full,
    Lean,
}

impl ObserverMode {
    fn parse(text: &str) -> Option<Self> {
        match text.to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "full" => Some(Self::Full),
            "lean" => Some(Self::Lean),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Full => "full",
            Self::Lean => "lean",
        }
    }

    fn resolved(self, diagnostic_output: bool) -> Self {
        match self {
            Self::Auto if diagnostic_output => Self::Full,
            Self::Auto => Self::Lean,
            other => other,
        }
    }
}

#[derive(Debug)]
struct Options {
    config: ConfigId,
    count: usize,
    warmup: Option<usize>,
    router: bool,
    verify: bool,
    raw: PathBuf,
    summary: Option<PathBuf>,
    meta: Option<PathBuf>,
    events: Option<PathBuf>,
    run_id: Option<String>,
    timeout_ms: u64,
    bus_capacity: Option<usize>,
    freeze_host_clock: bool,
    observer_mode: ObserverMode,
    stage_probe: Option<PathBuf>,
    pair_arrival_offset_us: Option<u64>,
}

impl Options {
    fn resolved_observer_mode(&self) -> ObserverMode {
        self.observer_mode
            .resolved(self.events.is_some() || self.stage_probe.is_some())
    }
}

fn usage() -> &'static str {
    "bench_gperf --config T0|T1|T2|T3|T5-hit|T5-miss --raw PATH [--count N] [--warmup N]\n\
     \x20 [--router] [--verify] [--summary PATH] [--meta PATH] [--events PATH]\n\
     \x20 [--observer-mode auto|full|lean] [--lean-observer] [--stage-probe PATH]\n\
     \x20 [--pair-arrival-offset-us N] [--run-id ID] [--timeout-ms N] [--bus-capacity N]\n\
     bench_gperf --summarize RAW.jsonl [RAW2.jsonl ...] [--out PATH]\n\
     Configs: T0 light control; T1 hot 8-image cache hit; T2 forced 8-image miss;\n\
     T3 cold process (no warmup, first sample miss); T5-hit/T5-miss paired\n\
     immediate light ping after heavy deliver. --verify parses bodies in a\n\
     separate process; timing runs must not pass --verify. --observer-mode auto\n\
     resolves to lean for timing runs and full when --events/--stage-probe is\n\
     requested; --events and --stage-probe require full. --lean-observer is an\n\
     alias for --observer-mode lean. --pair-arrival-offset-us N waits until\n\
     heavy.started + N before delivering light in T5 arms (planned minimum\n\
     offset, not a promise of simultaneous execution)."
}

fn parse_run(args: &[String]) -> Result<Options, String> {
    let mut config = None;
    let mut count = 100usize;
    let mut warmup = None;
    let mut router = false;
    let mut verify = false;
    let mut raw = None;
    let mut summary = None;
    let mut meta = None;
    let mut events = None;
    let mut run_id = None;
    let mut timeout_ms = DEFAULT_TIMEOUT_MS;
    let mut bus_capacity = None;
    let mut freeze_host_clock = false;
    let mut observer_mode = ObserverMode::Auto;
    let mut stage_probe = None;
    let mut pair_arrival_offset_us = None;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        let take = |i: &mut usize, name: &str| -> Result<String, String> {
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| format!("missing value for {name}"))
        };
        match arg {
            "--config" => config = Some(take(&mut i, arg)?),
            "--count" => {
                count = take(&mut i, arg)?
                    .parse()
                    .map_err(|_| "--count must be a positive integer".to_owned())?;
                if count == 0 {
                    return Err("--count must be positive".into());
                }
            }
            "--warmup" => {
                warmup = Some(
                    take(&mut i, arg)?
                        .parse()
                        .map_err(|_| "--warmup must be a non-negative integer".to_owned())?,
                );
            }
            "--router" => router = true,
            "--verify" => verify = true,
            "--freeze-host-clock" => freeze_host_clock = true,
            "--raw" => raw = Some(PathBuf::from(take(&mut i, arg)?)),
            "--summary" => summary = Some(PathBuf::from(take(&mut i, arg)?)),
            "--meta" => meta = Some(PathBuf::from(take(&mut i, arg)?)),
            "--events" => events = Some(PathBuf::from(take(&mut i, arg)?)),
            "--observer-mode" => {
                let value = take(&mut i, arg)?;
                let mode = ObserverMode::parse(&value).ok_or_else(|| {
                    format!("unknown --observer-mode {value} (expected auto, full or lean)")
                })?;
                if observer_mode != ObserverMode::Auto && observer_mode != mode {
                    return Err("conflicting --observer-mode/--lean-observer options".into());
                }
                observer_mode = mode;
            }
            "--lean-observer" => {
                if observer_mode == ObserverMode::Full {
                    return Err("--lean-observer conflicts with --observer-mode full".into());
                }
                observer_mode = ObserverMode::Lean;
            }
            "--stage-probe" => stage_probe = Some(PathBuf::from(take(&mut i, arg)?)),
            "--pair-arrival-offset-us" => {
                pair_arrival_offset_us = Some(take(&mut i, arg)?.parse().map_err(|_| {
                    "--pair-arrival-offset-us must be a non-negative integer".to_owned()
                })?);
            }
            "--run-id" => run_id = Some(take(&mut i, arg)?),
            "--timeout-ms" => {
                timeout_ms = take(&mut i, arg)?
                    .parse()
                    .map_err(|_| "--timeout-ms must be a positive integer".to_owned())?;
            }
            "--bus-capacity" => {
                bus_capacity = Some(
                    take(&mut i, arg)?
                        .parse()
                        .map_err(|_| "--bus-capacity must be a positive integer".to_owned())?,
                );
            }
            "-h" | "--help" => return Err("__HELP__".into()),
            other => return Err(format!("unknown argument: {other}")),
        }
        i += 1;
    }
    let config = config.ok_or_else(|| "--config is required".to_owned())?;
    let config = ConfigId::parse(&config).ok_or_else(|| format!("unknown --config {config}"))?;
    let raw = raw.ok_or_else(|| "--raw is required".to_owned())?;
    if timeout_ms == 0 {
        return Err("--timeout-ms must be positive".into());
    }
    let diagnostic_output = events.is_some() || stage_probe.is_some();
    let resolved_mode = observer_mode.resolved(diagnostic_output);
    if resolved_mode == ObserverMode::Lean && events.is_some() {
        return Err("--events requires --observer-mode full".into());
    }
    if resolved_mode == ObserverMode::Lean && stage_probe.is_some() {
        return Err("--stage-probe requires --observer-mode full".into());
    }
    if pair_arrival_offset_us.is_some() && !config.paired() {
        return Err("--pair-arrival-offset-us requires a paired config (T5-hit or T5-miss)".into());
    }
    Ok(Options {
        config,
        count,
        warmup,
        router,
        verify,
        raw,
        summary,
        meta,
        events,
        run_id,
        timeout_ms,
        bus_capacity,
        freeze_host_clock,
        observer_mode,
        stage_probe,
        pair_arrival_offset_us,
    })
}

#[derive(Clone, Debug)]
struct OpenRecord {
    class: String,
    at_us: u64,
    body_bytes: u64,
    images: Option<usize>,
    verify_ok: Option<bool>,
    verify_error: Option<String>,
}

struct RecorderSpec {
    probe: Arc<Probe>,
    primary_marker: String,
    primary_class: &'static str,
    light_marker: Option<String>,
    expected_urls: Arc<Vec<String>>,
    expected_min_body: usize,
    verify: bool,
    opens: Mutex<Vec<OpenRecord>>,
    fallback_scans: AtomicU64,
    dump_dir: Option<PathBuf>,
}

impl RecorderSpec {
    fn classify(&self, body: &str) -> String {
        let end = prefix_end(body, 512);
        let head = &body[..end];
        if head.contains(&self.primary_marker) {
            return self.primary_class.to_owned();
        }
        if let Some(marker) = &self.light_marker
            && head.contains(marker)
        {
            return "light".to_owned();
        }
        // The marker is normally in the first 512 bytes (the prompt leads the
        // last user content). If a build moves it, scan the whole body and
        // count that slower classification so the report does not hide it.
        self.fallback_scans.fetch_add(1, Ordering::Relaxed);
        if body.contains(&self.primary_marker) {
            return self.primary_class.to_owned();
        }
        if let Some(marker) = &self.light_marker
            && body.contains(marker)
        {
            return "light".to_owned();
        }
        "unknown".to_owned()
    }

    fn verify_body(&self, body: &str, class: &str) -> (Option<usize>, bool, Option<String>) {
        let parsed: Value = match serde_json::from_str(body) {
            Ok(value) => value,
            Err(error) => return (None, false, Some(format!("body is not JSON: {error}"))),
        };
        let content = parsed
            .get("input")
            .and_then(Value::as_array)
            .and_then(|items| items.last())
            .and_then(|item| item.get("content"))
            .and_then(Value::as_array);
        let Some(content) = content else {
            return (
                None,
                false,
                Some("last input item has no content array".into()),
            );
        };
        let urls: Vec<&str> = content
            .iter()
            .filter_map(|part| part.get("image_url").and_then(Value::as_str))
            .collect();
        let count = urls.len();
        let (expected, expected_min_body): (Vec<&str>, usize) = if class == "light" {
            (Vec::new(), 0)
        } else {
            (
                self.expected_urls.iter().map(String::as_str).collect(),
                self.expected_min_body,
            )
        };
        if urls != expected {
            return (
                Some(count),
                false,
                Some(format!(
                    "image URL order/identity mismatch: got {count} URLs, expected {}",
                    expected.len()
                )),
            );
        }
        if body.len() < expected_min_body {
            return (
                Some(count),
                false,
                Some(format!(
                    "body {} bytes is below the expected URL floor {}",
                    body.len(),
                    expected_min_body
                )),
            );
        }
        (Some(count), true, None)
    }
}

fn prefix_end(text: &str, max: usize) -> usize {
    let mut end = max.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

struct Recorder {
    spec: Arc<RecorderSpec>,
}

impl HttpBackend for Recorder {
    fn open(&self, req: &HttpRequest) -> Result<Box<dyn Read + 'static>, HttpFailure> {
        let at_us = self.spec.probe.now_us();
        let body = req.body.as_str();
        let class = self.spec.classify(body);
        if let Some(dir) = &self.spec.dump_dir {
            let _ = std::fs::write(dir.join(format!("body-{at_us}.json")), body);
        }
        let (images, verify_ok, verify_error) = if self.spec.verify {
            let (images, ok, error) = self.spec.verify_body(body, &class);
            (images, Some(ok), error)
        } else {
            (None, None, None)
        };
        self.spec
            .opens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(OpenRecord {
                class,
                at_us,
                body_bytes: body.len() as u64,
                images,
                verify_ok,
                verify_error,
            });
        Ok(Box::new(std::io::Cursor::new(DONE_SSE)))
    }
    fn interrupt(&self) {}
}

#[derive(Clone, Debug)]
struct Terminal {
    round: u64,
    kind: String,
    real_us: u64,
    kernel_outcome: Option<String>,
    reason: Option<String>,
    committed_us: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
struct EventLog {
    seq: u64,
    at_us: u64,
    real_us: u64,
    kind: String,
    trigger: Option<String>,
    round: Option<u64>,
    outcome: Option<String>,
    reason: Option<String>,
}

#[derive(Clone, Copy, Debug, Default)]
struct RoundStages {
    first_token_real_us: Option<u64>,
    first_action_real_us: Option<u64>,
    sent_kernel_us: Option<u64>,
    first_action_kernel_us: Option<u64>,
    opportunity_kernel_us: Option<u64>,
}

#[derive(Default)]
struct ObserverInner {
    events: Vec<EventLog>,
    round_started: HashMap<u64, u64>,
    committed: HashMap<u64, u64>,
    terminal: HashMap<Handle, Terminal>,
    terminal_counts: HashMap<Handle, u64>,
    round_stages: HashMap<u64, RoundStages>,
}

impl ObserverInner {
    /// Record only the timestamps that can answer first_token/first_action/ttfa.
    /// `round.first_action` and `round.first_token` carry the observer arrival
    /// instant; `round.timeline` carries kernel host-clock anchors (sent,
    /// opportunity, first_action). A missing stamp stays None; it is never
    /// inferred from a neighbour.
    fn note_stage(&mut self, event: &ObsEvent, real_us: u64) {
        match &event.kind {
            EventKind::RoundFirstToken => {
                if let Some(round) = event.round {
                    self.round_stages
                        .entry(round)
                        .or_default()
                        .first_token_real_us
                        .get_or_insert(real_us);
                }
            }
            EventKind::RoundFirstAction => {
                if let Some(round) = event.round {
                    self.round_stages
                        .entry(round)
                        .or_default()
                        .first_action_real_us
                        .get_or_insert(real_us);
                }
            }
            EventKind::Other(name) if name == "round.timeline" => {
                if let Some(round) = event.round {
                    let stages = self.round_stages.entry(round).or_default();
                    if stages.sent_kernel_us.is_none() {
                        stages.sent_kernel_us = event.data.get("sent_us").and_then(Value::as_u64);
                    }
                    if stages.first_action_kernel_us.is_none() {
                        stages.first_action_kernel_us =
                            event.data.get("first_action_us").and_then(Value::as_u64);
                    }
                    if stages.opportunity_kernel_us.is_none() {
                        stages.opportunity_kernel_us =
                            event.data.get("opportunity_us").and_then(Value::as_u64);
                    }
                }
            }
            _ => {}
        }
    }
}

struct Observer {
    probe: Arc<Probe>,
    stop: StopHandle,
    mode: ObserverMode,
    inner: Mutex<ObserverInner>,
    lean_events_seen: AtomicU64,
}

impl Observer {
    fn new(probe: Arc<Probe>, stop: StopHandle, mode: ObserverMode) -> Self {
        debug_assert!(mode != ObserverMode::Auto, "observer mode must be resolved");
        Self {
            probe,
            stop,
            mode,
            inner: Mutex::new(ObserverInner::default()),
            lean_events_seen: AtomicU64::new(0),
        }
    }

    fn on_event(&self, event: &ObsEvent) {
        match self.mode {
            ObserverMode::Full => {
                let real_us = self.probe.now_us();
                self.on_event_full(event, real_us);
            }
            _ => self.on_event_lean(event),
        }
    }

    /// Diagnostic observer: keeps an EventLog row for every event and the full
    /// per-round bookkeeping. This is the only mode that can write --events or
    /// --stage-probe. Its per-event allocations and clock reads are inside the
    /// timed interval, so full-mode numbers must not be mixed with lean ones.
    fn on_event_full(&self, event: &ObsEvent, real_us: u64) {
        let kind = event.kind.as_str().to_owned();
        let is_terminal = matches!(
            &event.kind,
            EventKind::RoundFinished | EventKind::RoundAborted
        );
        let outcome = event
            .data
            .get("outcome")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let reason = event
            .data
            .get("reason")
            .and_then(Value::as_str)
            .map(str::to_owned);
        {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.events.push(EventLog {
                seq: event.seq,
                at_us: event.at_us,
                real_us,
                kind: kind.clone(),
                trigger: event
                    .trigger
                    .map(|handle| TriggerRef::from_handle(handle).label()),
                round: event.round,
                outcome: outcome.clone(),
                reason: reason.clone(),
            });
            match &event.kind {
                EventKind::RoundStarted => {
                    if let Some(round) = event.round {
                        inner.round_started.insert(round, real_us);
                    }
                }
                EventKind::RoundCommitted => {
                    if let Some(round) = event.round {
                        inner.committed.insert(round, real_us);
                    }
                }
                EventKind::RoundFinished | EventKind::RoundAborted => {
                    if let Some(handle) = event.trigger {
                        let round = event.round.unwrap_or(0);
                        let committed_us = inner.committed.get(&round).copied();
                        let terminal_reason = if matches!(&event.kind, EventKind::RoundAborted) {
                            reason
                                .clone()
                                .or_else(|| Some("round.aborted without reason".into()))
                        } else {
                            None
                        };
                        inner.terminal.insert(
                            handle,
                            Terminal {
                                round,
                                kind: kind.clone(),
                                real_us,
                                kernel_outcome: outcome.clone(),
                                reason: terminal_reason,
                                committed_us,
                            },
                        );
                        *inner.terminal_counts.entry(handle).or_insert(0) += 1;
                    }
                }
                _ => {}
            }
            inner.note_stage(event, real_us);
        }
        if is_terminal {
            // Wake the host driver: its StopHandle wait returns and the next
            // pump step runs immediately rather than sleeping a fixed 1 ms.
            self.stop.wake();
        }
    }

    /// Lean timing observer. Events that do not feed raw fields return before
    /// any clock read, allocation, string copy or mutex. The fields that do
    /// feed raw are kept with the same bookkeeping as full mode (no EventLog
    /// Vec, no per-event kind/trigger/outcome/reason copies).
    fn on_event_lean(&self, event: &ObsEvent) {
        self.lean_events_seen.fetch_add(1, Ordering::Relaxed);
        let is_terminal = matches!(
            &event.kind,
            EventKind::RoundFinished | EventKind::RoundAborted
        );
        let is_timeline = matches!(&event.kind, EventKind::Other(name) if name == "round.timeline");
        if !(is_terminal
            || is_timeline
            || matches!(
                &event.kind,
                EventKind::RoundStarted
                    | EventKind::RoundCommitted
                    | EventKind::RoundFirstToken
                    | EventKind::RoundFirstAction
            ))
        {
            return;
        }
        let real_us = self.probe.now_us();
        {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match &event.kind {
                EventKind::RoundStarted => {
                    if let Some(round) = event.round {
                        inner.round_started.insert(round, real_us);
                    }
                }
                EventKind::RoundCommitted => {
                    if let Some(round) = event.round {
                        inner.committed.insert(round, real_us);
                    }
                }
                EventKind::RoundFinished | EventKind::RoundAborted => {
                    if let Some(handle) = event.trigger {
                        let round = event.round.unwrap_or(0);
                        let committed_us = inner.committed.get(&round).copied();
                        let outcome = event
                            .data
                            .get("outcome")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        let reason = event
                            .data
                            .get("reason")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        let terminal_reason = if matches!(&event.kind, EventKind::RoundAborted) {
                            reason.or_else(|| Some("round.aborted without reason".into()))
                        } else {
                            None
                        };
                        inner.terminal.insert(
                            handle,
                            Terminal {
                                round,
                                kind: event.kind.as_str().to_owned(),
                                real_us,
                                kernel_outcome: outcome,
                                reason: terminal_reason,
                                committed_us,
                            },
                        );
                        *inner.terminal_counts.entry(handle).or_insert(0) += 1;
                    }
                }
                _ => inner.note_stage(event, real_us),
            }
        }
        if is_terminal {
            self.stop.wake();
        }
    }

    fn terminal_count(&self, handle: Handle) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .terminal_counts
            .get(&handle)
            .copied()
            .unwrap_or(0)
    }

    fn last_terminal(&self, handle: Handle) -> Option<Terminal> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .terminal
            .get(&handle)
            .cloned()
    }

    fn round_started_us(&self, round: u64) -> Option<u64> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .round_started
            .get(&round)
            .copied()
    }

    fn round_stages(&self, round: u64) -> Option<RoundStages> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .round_stages
            .get(&round)
            .copied()
    }

    /// Events seen by the observer (lean counts without retaining rows).
    fn total_events(&self) -> u64 {
        match self.mode {
            ObserverMode::Full => self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .events
                .len() as u64,
            _ => self.lean_events_seen.load(Ordering::Relaxed),
        }
    }

    fn event_log_len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .events
            .len()
    }

    fn events_since(&self, cursor: usize) -> Vec<EventLog> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner
            .events
            .get(cursor..)
            .map(|events| events.to_vec())
            .unwrap_or_default()
    }

    fn all_events(&self) -> Vec<EventLog> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .events
            .clone()
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
struct QuiescenceWaits {
    total_us: u64,
    transport_idle_us: u64,
    archive_visible_us: u64,
    host_stop_us: u64,
    transport_calls: u32,
    archive_calls: u32,
    host_stop_calls: u32,
    transport_last_returned: Option<bool>,
    archive_last_returned: Option<bool>,
    sequence: Vec<String>,
}

impl QuiescenceWaits {
    fn record_transport(&mut self, elapsed_us: u64, returned: bool) {
        self.total_us = self.total_us.saturating_add(elapsed_us);
        self.transport_idle_us = self.transport_idle_us.saturating_add(elapsed_us);
        self.transport_calls = self.transport_calls.saturating_add(1);
        self.transport_last_returned = Some(returned);
        self.sequence.push("transport_idle".into());
    }

    fn record_archive(&mut self, elapsed_us: u64, returned: bool) {
        self.total_us = self.total_us.saturating_add(elapsed_us);
        self.archive_visible_us = self.archive_visible_us.saturating_add(elapsed_us);
        self.archive_calls = self.archive_calls.saturating_add(1);
        self.archive_last_returned = Some(returned);
        self.sequence.push("archive_visible".into());
    }

    fn record_host_stop(&mut self, elapsed_us: u64) {
        self.total_us = self.total_us.saturating_add(elapsed_us);
        self.host_stop_us = self.host_stop_us.saturating_add(elapsed_us);
        self.host_stop_calls = self.host_stop_calls.saturating_add(1);
        self.sequence.push("host_stop".into());
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
struct Sample {
    schema: String,
    run_id: String,
    config: String,
    phase: String,
    iteration: usize,
    task_id: String,
    class: String,
    expected_images: usize,
    cache_eligible: bool,
    outcome: String,
    reason: Option<String>,
    kernel_outcome: Option<String>,
    started_us: u64,
    deliver_return_us: Option<u64>,
    round_started_us: Option<u64>,
    committed_us: Option<u64>,
    finished_us: Option<u64>,
    local_finish_us: Option<u64>,
    ser_us: Option<u64>,
    quiescent_us: Option<u64>,
    quiescent_at_us: Option<u64>,
    quiescent: bool,
    harness_wait_us: u64,
    #[serde(default)]
    terminal_wait_us: u64,
    #[serde(default)]
    quiescence_timeout: bool,
    #[serde(default)]
    quiescence_waits: QuiescenceWaits,
    body_bytes: Option<u64>,
    images: Option<usize>,
    verify_ok: Option<bool>,
    verify_error: Option<String>,
    open_count: u64,
    cache_hits_delta: u64,
    cache_misses_delta: u64,
    cache_inserts_delta: u64,
    cache_evictions_delta: u64,
    cache_hit: Option<bool>,
    cache_expected_ok: Option<bool>,
    requests_delta: u64,
    completed_delta: u64,
    failed_delta: u64,
    cancelled_delta: u64,
    in_flight_after: u64,
    lanes_busy_after: u64,
    lanes_created_total: u64,
    lanes_reused_total: u64,
    lanes_discarded_total: u64,
    bridge_outstanding_after: usize,
    archive_caught_up: Option<bool>,
    archive_queued: Option<u64>,
    archive_done: Option<u64>,
    bus_dropped: u64,
    bus_latest_seq: u64,
    bus_emitted: u64,
    // ---- gperf-sample-v2 additive fields (all optional so v1 raw still loads) ----
    /// Resolved observer mode for this row: "lean" or "full".
    #[serde(default)]
    observer_mode: Option<String>,
    /// Real Probe time at the start of this iteration's preparation, before
    /// force_miss staging, open-counter reset and stat snapshots.
    #[serde(default)]
    prep_started_us: Option<u64>,
    /// prep_started_us -> started_us (staging + reset + counter reads).
    #[serde(default)]
    prep_us: Option<u64>,
    /// finished_us - prep_started_us: terminal latency including per-iteration
    /// preparation. Not the primary T_local_finish series.
    #[serde(default)]
    prep_inclusive_finish_us: Option<u64>,
    /// quiescent_at_us - prep_started_us: full iteration cycle from prep start
    /// to observed quiescence; None when quiescence timed out.
    #[serde(default)]
    iteration_cycle_us: Option<u64>,
    /// light.started_us - heavy.started_us in a paired T5 iteration (None for
    /// unpaired configs and when light/primary was not started).
    #[serde(default)]
    pair_arrival_offset_us: Option<u64>,
    /// max(heavy.finished, light.finished) - heavy.started_us in a paired
    /// iteration; None unless both legs reached a terminal event.
    #[serde(default)]
    pair_complete_us: Option<u64>,
    /// Requested minimum offset for the paired arm (None = immediate after
    /// heavy deliver returned). The actual offset is pair_arrival_offset_us.
    #[serde(default)]
    pair_arrival_planned_offset_us: Option<u64>,
    /// Observer real time of round.first_token minus this leg's start; None
    /// when no such event was observed (the DONE_SSE backend has no tokens).
    #[serde(default)]
    first_token_us: Option<u64>,
    /// Observer real time of round.first_action minus this leg's start; None
    /// when no action was observed (the DONE_SSE backend has no action).
    #[serde(default)]
    first_action_us: Option<u64>,
    /// Kernel host-clock sent_us -> first_action_us from the round.timeline
    /// event. Only populated for real (non-frozen) host clocks and when both
    /// anchors and a first_action exist; never inferred from local_finish_us.
    #[serde(default)]
    ttfa_us: Option<u64>,
    /// Kernel host-clock opportunity_us -> first_action_us; same availability
    /// rule as ttfa_us. This is a local harness metric, not Provider TTFA.
    #[serde(default)]
    opportunity_ttfa_us: Option<u64>,
    /// Explicit cache expectation: ineligible | dynamic | observed |
    /// hit_required | miss_required. Only hit_required/miss_required rows
    /// make cache_expected_ok a hard pass/fail check.
    #[serde(default)]
    cache_expectation: Option<String>,
}

struct IterResult {
    samples: Vec<Sample>,
    stop_run: bool,
    error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
struct StageStamp {
    seq: u64,
    kind: String,
    real_us: u64,
    rel_heavy_us: i64,
    rel_light_us: Option<i64>,
    trigger: Option<String>,
    round: Option<u64>,
    outcome: Option<String>,
}

/// One measured iteration of harness-observable stage timestamps. These are
/// EventObserver receipt times for existing kernel events (trigger/round/
/// effect/terminal), not internal kernel-function probe points.
#[derive(Clone, Debug, Serialize)]
struct StageProbeRow {
    schema: String,
    run_id: String,
    config: String,
    iteration: usize,
    phase: String,
    prep_started_us: Option<u64>,
    started_heavy_us: u64,
    started_light_us: Option<u64>,
    quiescent_at_us: Option<u64>,
    stages: Vec<StageStamp>,
}

#[cfg(feature = "sqlite")]
fn archive_ready(host: &Host) -> bool {
    !host.archive().is_wired() || host.archive().writes_ready()
}

#[cfg(not(feature = "sqlite"))]
fn archive_ready(_host: &Host) -> bool {
    true
}

#[cfg(feature = "sqlite")]
fn archive_state(host: &Host) -> (Option<bool>, Option<u64>, Option<u64>) {
    let archive = host.archive();
    let (queued, done) = archive.writer_watermark();
    (Some(archive.caught_up()), Some(queued), Some(done))
}

#[cfg(not(feature = "sqlite"))]
fn archive_state(_host: &Host) -> (Option<bool>, Option<u64>, Option<u64>) {
    (None, None, None)
}

/// Wait for the archive writer to make every accepted point visible. Uses the
/// existing archive Condvar/helper wait; only valid while this single harness
/// thread submits no new archive points. Returns true when there is no wired
/// writer or the writer reports visibility.
#[cfg(feature = "sqlite")]
fn wait_archive_visible(host: &Host, remaining: Duration) -> bool {
    let archive = host.archive();
    !archive.is_wired() || archive.await_writes(remaining)
}

#[cfg(not(feature = "sqlite"))]
fn wait_archive_visible(_host: &Host, _remaining: Duration) -> bool {
    true
}

fn bench_quiescent(host: &Host, http: &HttpTransport) -> bool {
    let stats = http.stats();
    host.rounds().is_empty()
        && host.llm_rounds().is_empty()
        && host.bridge().outstanding() == 0
        && stats.in_flight == 0
        && stats.lanes_busy == 0
        && archive_ready(host)
}

/// Step the host until done is true or the real deadline passes. This is the
/// terminal-event wait (not the post-terminal quiescence wait): it sleeps on
/// the host StopHandle notification and never polls on a fixed interval; the
/// deadline is the single safety bound. Returns (done, accumulated_wait_us).
fn pump_until(
    host: &mut Host,
    probe: &Probe,
    stop: &StopHandle,
    deadline: Instant,
    frozen_now_us: Option<u64>,
    mut done: impl FnMut(&Host) -> bool,
) -> (bool, u64) {
    let mut waited_us = 0u64;
    loop {
        let seen = stop.generation();
        host.step(frozen_now_us.unwrap_or_else(|| probe.now_us()));
        if done(host) {
            return (true, waited_us);
        }
        let now = Instant::now();
        if now >= deadline {
            return (false, waited_us);
        }
        let budget = deadline.saturating_duration_since(now);
        let wait_start = Instant::now();
        stop.wait(Some(budget), seen);
        waited_us = waited_us.saturating_add(wait_start.elapsed().as_micros() as u64);
    }
}

struct Bench {
    h: Host,
    p: Arc<Probe>,
    stop: StopHandle,
    observer: Arc<Observer>,
    recorder: Arc<RecorderSpec>,
    http: HttpTransport,
    bus: EventBus,
    heavy: Handle,
    light: Option<Handle>,
    config: ConfigId,
    prepared: Vec<PreparedImage>,
    run_id: String,
    timeout: Duration,
    frozen_now_us: Option<u64>,
    observer_mode: ObserverMode,
    pair_arrival_offset_us: Option<u64>,
}

impl Bench {
    fn execute_iteration(&mut self, iteration: usize, phase: &str) -> IterResult {
        // Preparation starts here. force_miss staging, recorder reset, stat
        // snapshots and any planned pair wait are all visible in prep_us or
        // the paired arrival offset; none of them is silently dropped.
        let prep_started_at = self.p.now_us();
        if self.config.force_miss() && !self.prepared.is_empty() {
            let block = perf::staged_block(self.prepared.clone(), self.p.now_us());
            self.h.stage_for_live(block);
        }
        self.recorder
            .opens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        let stats_before = self.http.stats();
        let heavy_base = self.observer.terminal_count(self.heavy);
        let heavy = self.heavy;
        let light_handle = self.light;
        let light_base = light_handle
            .map(|handle| self.observer.terminal_count(handle))
            .unwrap_or(0);
        let timeout = self.timeout;
        let host_now = self.frozen_now_us.unwrap_or_else(|| self.p.now_us());

        let started_heavy = self.p.now_us();
        let prep_us = started_heavy.saturating_sub(prep_started_at);
        let delivered_heavy = self.h.deliver(
            Event::ExternalChannel {
                channel: "bench".into(),
            },
            host_now,
        );
        let return_heavy = self.p.now_us();

        let mut started_light = None;
        let mut delivered_light = 0usize;
        let mut return_light = None;
        if light_handle.is_some() {
            if let Some(offset) = self.pair_arrival_offset_us {
                // Planned minimum heavy->light offset. This is still a
                // synchronous host: when heavy's deliver already ran longer
                // than the plan, actual >= planned and the raw row records
                // both values. It never claims simultaneous execution.
                let target = started_heavy.saturating_add(offset);
                while self.p.now_us() < target {
                    std::hint::spin_loop();
                }
            }
            let started = self.p.now_us();
            started_light = Some(started);
            delivered_light = self.h.deliver(
                Event::ExternalChannel {
                    channel: "light".into(),
                },
                host_now,
            );
            return_light = Some(self.p.now_us());
        }
        let heavy_launched = delivered_heavy == 1;
        let light_launched = light_handle.is_some() && delivered_light == 1;

        let observer = self.observer.clone();
        // One safety deadline is shared by the terminal wait and the whole
        // post-terminal quiescence wait for this iteration. It is never reset
        // by a sub-wait and is not a sampling cadence.
        let wait_deadline = Instant::now() + timeout;
        let mut terminal_wait_us = 0u64;
        let mut terminal_ok = true;
        if heavy_launched || light_launched {
            let (ok, waited) = pump_until(
                &mut self.h,
                &self.p,
                &self.stop,
                wait_deadline,
                self.frozen_now_us,
                |_host| {
                    let heavy_done = !heavy_launched || observer.terminal_count(heavy) > heavy_base;
                    let light_done = match light_handle {
                        Some(handle) if light_launched => {
                            observer.terminal_count(handle) > light_base
                        }
                        _ => true,
                    };
                    heavy_done && light_done
                },
            );
            terminal_ok = ok;
            terminal_wait_us = waited;
        }

        // Post-terminal quiescence uses subsystem conditions directly: after a
        // host step/predicate check it calls HttpTransport::wait_quiescent and
        // archive.await_writes with the remaining shared budget, then rechecks
        // the full predicate with another host step. Only residual Host/device
        // state can then wait on the StopHandle (event-driven, same deadline).
        // A false result is recorded as quiescence_timeout; it is never turned
        // into a completed quiescence and never discards the sample.
        let mut quiescence_waits = QuiescenceWaits::default();
        let mut quiescent = false;
        loop {
            if Instant::now() >= wait_deadline {
                break;
            }
            let step_now = self.frozen_now_us.unwrap_or_else(|| self.p.now_us());
            self.h.step(step_now);
            if bench_quiescent(&self.h, &self.http) {
                quiescent = true;
                break;
            }
            let remaining = wait_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let wait_start = Instant::now();
            let transport_ok = self.http.wait_quiescent(remaining);
            let transport_elapsed = wait_start.elapsed().as_micros() as u64;
            quiescence_waits.record_transport(transport_elapsed, transport_ok);
            if Instant::now() >= wait_deadline {
                break;
            }
            let remaining = wait_deadline.saturating_duration_since(Instant::now());
            let wait_start = Instant::now();
            let archive_ok = wait_archive_visible(&self.h, remaining);
            let archive_elapsed = wait_start.elapsed().as_micros() as u64;
            quiescence_waits.record_archive(archive_elapsed, archive_ok);
            if Instant::now() >= wait_deadline {
                break;
            }
            // Recheck after the direct waits with a fresh host step and a
            // fresh generation read before that step so a wake is not lost.
            let seen_after_waits = self.stop.generation();
            let step_now = self.frozen_now_us.unwrap_or_else(|| self.p.now_us());
            self.h.step(step_now);
            if bench_quiescent(&self.h, &self.http) {
                quiescent = true;
                break;
            }
            let remaining = wait_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            // Transport and archive have just reported idle/visible; any
            // remaining condition is Host/device state advanced by host events.
            let wait_start = Instant::now();
            self.stop.wait(Some(remaining), seen_after_waits);
            quiescence_waits.record_host_stop(wait_start.elapsed().as_micros() as u64);
        }
        let quiescence_timeout = !quiescent;
        let harness_wait_us = terminal_wait_us.saturating_add(quiescence_waits.total_us);
        let quiescent_at = quiescent.then(|| self.p.now_us());

        let stats_after = self.http.stats();
        let opens = std::mem::take(
            &mut *self
                .recorder
                .opens
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let bridge_outstanding = self.h.bridge().outstanding();
        let (archive_caught_up, archive_queued, archive_done) = archive_state(&self.h);
        let bus = self.bus.stats();
        let timeout_us = timeout.as_micros() as u64;

        // Resolve each leg's terminal once, outside the row closure, so the
        // paired fields use exactly the same terminal instants as the rows.
        let heavy_terminal_row =
            if delivered_heavy == 1 && observer.terminal_count(heavy) > heavy_base {
                observer.last_terminal(heavy)
            } else {
                None
            };
        let light_terminal_row = match light_handle {
            Some(handle)
                if delivered_light == 1 && observer.terminal_count(handle) > light_base =>
            {
                observer.last_terminal(handle)
            }
            _ => None,
        };
        let pair_complete_us = if light_handle.is_some() {
            match (&heavy_terminal_row, &light_terminal_row) {
                (Some(heavy_terminal), Some(light_terminal)) => Some(
                    heavy_terminal
                        .real_us
                        .max(light_terminal.real_us)
                        .saturating_sub(started_heavy),
                ),
                _ => None,
            }
        } else {
            None
        };
        let pair_arrival_offset_us =
            started_light.map(|started| started.saturating_sub(started_heavy));

        let mut samples = Vec::new();
        let primary_class = self.config.primary_class();
        let make_row = |class: &str,
                        started: u64,
                        deliver_return: Option<u64>,
                        delivered: usize,
                        is_primary: bool|
         -> Sample {
            let class_opens: Vec<&OpenRecord> =
                opens.iter().filter(|open| open.class == class).collect();
            let open = class_opens.first().copied();
            let open_count = class_opens.len() as u64;
            let terminal = if delivered == 1 {
                if is_primary {
                    heavy_terminal_row.clone()
                } else {
                    light_terminal_row.clone()
                }
            } else {
                None
            };
            let (outcome, reason, kernel_outcome) = if delivered != 1 {
                (
                    "deliver_refused".to_owned(),
                    Some(format!("deliver returned {delivered}")),
                    None,
                )
            } else if let Some(terminal) = &terminal {
                if terminal.kind == "round.finished" {
                    (
                        "completed".to_owned(),
                        None,
                        terminal.kernel_outcome.clone(),
                    )
                } else {
                    ("aborted".to_owned(), terminal.reason.clone(), None)
                }
            } else if !terminal_ok {
                (
                    "timeout".to_owned(),
                    Some(format!("no terminal round event within {timeout_us} us")),
                    None,
                )
            } else {
                (
                    "unfinished".to_owned(),
                    Some("terminal event did not advance".into()),
                    None,
                )
            };
            let finished_us = terminal.as_ref().map(|terminal| terminal.real_us);
            let local_finish_us = finished_us.map(|finished| finished.saturating_sub(started));
            let ser_us = open.map(|open| open.at_us.saturating_sub(started));
            let prep_inclusive_finish_us =
                finished_us.map(|finished| finished.saturating_sub(prep_started_at));
            let iteration_cycle_us = quiescent_at.map(|at| at.saturating_sub(prep_started_at));
            let stages = terminal
                .as_ref()
                .and_then(|terminal| observer.round_stages(terminal.round))
                .unwrap_or_default();
            let first_token_us = stages
                .first_token_real_us
                .map(|at| at.saturating_sub(started));
            let first_action_us = stages
                .first_action_real_us
                .map(|at| at.saturating_sub(started));
            // Kernel host-clock anchors only make sense on a real host clock;
            // the frozen diagnostic clocks every anchor to the same value.
            let (ttfa_us, opportunity_ttfa_us) = if self.frozen_now_us.is_none() {
                (
                    stages
                        .first_action_kernel_us
                        .zip(stages.sent_kernel_us)
                        .and_then(|(action, sent)| action.checked_sub(sent)),
                    stages
                        .first_action_kernel_us
                        .zip(stages.opportunity_kernel_us)
                        .and_then(|(action, opportunity)| action.checked_sub(opportunity)),
                )
            } else {
                (None, None)
            };
            let round_started_us = terminal
                .as_ref()
                .and_then(|terminal| observer.round_started_us(terminal.round));
            let committed_us = terminal.as_ref().and_then(|terminal| terminal.committed_us);
            let cache_eligible = is_primary && self.config.cache_eligible();
            let hits = stats_after
                .cache_hits
                .saturating_sub(stats_before.cache_hits);
            let misses = stats_after
                .cache_misses
                .saturating_sub(stats_before.cache_misses);
            let cache_hit = cache_eligible.then_some(hits > 0);
            let cache_expectation = if !cache_eligible {
                "ineligible"
            } else {
                match self.config {
                    ConfigId::T1 | ConfigId::T5Hit if self.frozen_now_us.is_some() => {
                        "hit_required"
                    }
                    ConfigId::T1 | ConfigId::T5Hit => "dynamic",
                    ConfigId::T2 | ConfigId::T5Miss => "miss_required",
                    _ => "observed",
                }
            };
            let cache_expected_ok = match cache_expectation {
                "hit_required" if delivered == 1 => Some(hits == 1 && misses == 0),
                "miss_required" if delivered == 1 => Some(hits == 0 && misses == 1),
                "hit_required" | "miss_required" => Some(false),
                _ => None,
            };
            let (images, verify_ok, verify_error) = match open {
                Some(open) => (open.images, open.verify_ok, open.verify_error.clone()),
                None => (None, None, None),
            };
            Sample {
                schema: "gperf-sample-v2".into(),
                run_id: self.run_id.clone(),
                config: self.config.label().into(),
                phase: phase.into(),
                iteration,
                task_id: format!("{}-{:06}-{}", self.config.label(), iteration, class),
                class: class.into(),
                expected_images: if class == "light" {
                    0
                } else {
                    self.config.images()
                },
                cache_eligible,
                outcome,
                reason,
                kernel_outcome,
                started_us: started,
                deliver_return_us: deliver_return,
                round_started_us,
                committed_us,
                finished_us,
                local_finish_us,
                ser_us,
                quiescent_us: quiescent_at.map(|at| at.saturating_sub(started)),
                quiescent_at_us: quiescent_at,
                quiescent,
                harness_wait_us,
                terminal_wait_us,
                quiescence_timeout,
                quiescence_waits: quiescence_waits.clone(),
                body_bytes: open.map(|open| open.body_bytes),
                images,
                verify_ok,
                verify_error,
                open_count,
                cache_hits_delta: hits,
                cache_misses_delta: misses,
                cache_inserts_delta: stats_after
                    .cache_inserts
                    .saturating_sub(stats_before.cache_inserts),
                cache_evictions_delta: stats_after
                    .cache_evictions
                    .saturating_sub(stats_before.cache_evictions),
                cache_hit,
                cache_expected_ok,
                requests_delta: stats_after.requests.saturating_sub(stats_before.requests),
                completed_delta: stats_after.completed.saturating_sub(stats_before.completed),
                failed_delta: stats_after.failed.saturating_sub(stats_before.failed),
                cancelled_delta: stats_after.cancelled.saturating_sub(stats_before.cancelled),
                in_flight_after: stats_after.in_flight,
                lanes_busy_after: stats_after.lanes_busy,
                lanes_created_total: stats_after.lanes_created,
                lanes_reused_total: stats_after.lanes_reused,
                lanes_discarded_total: stats_after.lanes_discarded,
                bridge_outstanding_after: bridge_outstanding,
                archive_caught_up,
                archive_queued,
                archive_done,
                bus_dropped: bus.dropped,
                bus_latest_seq: bus.latest_seq,
                bus_emitted: bus.emitted,
                observer_mode: Some(self.observer_mode.as_str().to_owned()),
                prep_started_us: Some(prep_started_at),
                prep_us: Some(prep_us),
                prep_inclusive_finish_us,
                iteration_cycle_us,
                pair_arrival_offset_us,
                pair_complete_us,
                pair_arrival_planned_offset_us: self.pair_arrival_offset_us,
                first_token_us,
                first_action_us,
                ttfa_us,
                opportunity_ttfa_us,
                cache_expectation: Some(cache_expectation.to_owned()),
            }
        };

        samples.push(make_row(
            primary_class,
            started_heavy,
            Some(return_heavy),
            delivered_heavy,
            true,
        ));
        if light_handle.is_some() {
            samples.push(make_row(
                "light",
                started_light.unwrap_or(started_heavy),
                return_light,
                delivered_light,
                false,
            ));
        }
        let stop_run = (!terminal_ok && (heavy_launched || light_launched)) || !quiescent;
        let error = if stop_run {
            Some(if !terminal_ok && (heavy_launched || light_launched) {
                "iteration did not reach a terminal round event before the timeout".to_owned()
            } else {
                "iteration did not reach host/transport/archive/device quiescence before the timeout".to_owned()
            })
        } else {
            None
        };
        IterResult {
            samples,
            stop_run,
            error,
        }
    }
}

// ---- process CPU / memory sampling (outer monitor, never on the timed path) ----

#[derive(Clone, Debug, Default, Serialize)]
struct ProcSample {
    user_us: Option<u64>,
    system_us: Option<u64>,
    rss_bytes: Option<u64>,
    peak_rss_bytes: Option<u64>,
    private_bytes: Option<u64>,
}

#[cfg(windows)]
fn proc_sample() -> ProcSample {
    use std::ffi::c_void;
    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    #[repr(C)]
    struct MemoryCountersEx {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
        private_usage: usize,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn GetProcessTimes(
            handle: *mut c_void,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
    }
    #[link(name = "psapi")]
    unsafe extern "system" {
        fn GetProcessMemoryInfo(
            handle: *mut c_void,
            counters: *mut MemoryCountersEx,
            cb: u32,
        ) -> i32;
    }
    let mut out = ProcSample::default();
    unsafe {
        let handle = GetCurrentProcess();
        let mut creation = FileTime { low: 0, high: 0 };
        let mut exit = FileTime { low: 0, high: 0 };
        let mut kernel = FileTime { low: 0, high: 0 };
        let mut user = FileTime { low: 0, high: 0 };
        if GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) != 0 {
            let ticks = |time: &FileTime| ((time.high as u64) << 32 | time.low as u64) / 10;
            out.system_us = Some(ticks(&kernel));
            out.user_us = Some(ticks(&user));
        }
        let mut counters = MemoryCountersEx {
            cb: 0,
            page_fault_count: 0,
            peak_working_set_size: 0,
            working_set_size: 0,
            quota_peak_paged_pool_usage: 0,
            quota_paged_pool_usage: 0,
            quota_peak_non_paged_pool_usage: 0,
            quota_non_paged_pool_usage: 0,
            pagefile_usage: 0,
            peak_pagefile_usage: 0,
            private_usage: 0,
        };
        counters.cb = std::mem::size_of::<MemoryCountersEx>() as u32;
        if GetProcessMemoryInfo(handle, &mut counters, counters.cb) != 0 {
            out.rss_bytes = Some(counters.working_set_size as u64);
            out.peak_rss_bytes = Some(counters.peak_working_set_size as u64);
            out.private_bytes = Some(counters.private_usage as u64);
        }
    }
    out
}

#[cfg(not(windows))]
fn proc_sample() -> ProcSample {
    // This pilot was exercised on Windows; no other platform CPU/memory is
    // inferred. Missing values stay null in the report.
    ProcSample::default()
}

fn proc_delta_json(start: &ProcSample, end: &ProcSample) -> Value {
    let delta = |a: Option<u64>, b: Option<u64>| match (a, b) {
        (Some(a), Some(b)) => Some(b.saturating_sub(a)),
        _ => None,
    };
    let user = delta(start.user_us, end.user_us);
    let system = delta(start.system_us, end.system_us);
    let total = match (user, system) {
        (Some(u), Some(s)) => Some(u.saturating_add(s)),
        _ => None,
    };
    json!({
        "cpu_user_ms": user.map(|us| us as f64 / 1000.0),
        "cpu_system_ms": system.map(|us| us as f64 / 1000.0),
        "cpu_total_ms": total.map(|us| us as f64 / 1000.0),
        "rss_start_bytes": start.rss_bytes,
        "rss_end_bytes": end.rss_bytes,
        "private_end_bytes": end.private_bytes,
        "peak_rss_bytes": end.peak_rss_bytes,
        "peak_private_bytes": end.private_bytes,
    })
}

// ---- statistics (nearest rank; no winsorizing / filtering) ----

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Quantiles {
    n: usize,
    p50: Option<u64>,
    p95: Option<u64>,
    p99: Option<u64>,
    p99_9: Option<u64>,
    min: Option<u64>,
    max: Option<u64>,
    mean_us: Option<f64>,
    ge_1ms: u64,
    ge_5ms: u64,
    ge_10ms: u64,
    slowest: Vec<Slowest>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Slowest {
    task_id: String,
    value_us: u64,
}

fn nearest_rank(sorted: &[u64], numerator: usize, denominator: usize) -> Option<u64> {
    let n = sorted.len();
    if n == 0 {
        return None;
    }
    let rank = (n.saturating_mul(numerator)).div_ceil(denominator).max(1);
    sorted.get(rank - 1).copied()
}

fn quantiles(values: &[(u64, String)]) -> Quantiles {
    let mut sorted: Vec<u64> = values.iter().map(|(value, _)| *value).collect();
    sorted.sort_unstable();
    let n = sorted.len();
    if n == 0 {
        return Quantiles::default();
    }
    let mean = sorted.iter().map(|value| *value as f64).sum::<f64>() / n as f64;
    let mut slowest: Vec<Slowest> = values
        .iter()
        .map(|(value, task_id)| Slowest {
            task_id: task_id.clone(),
            value_us: *value,
        })
        .collect();
    slowest.sort_by(|a, b| {
        b.value_us
            .cmp(&a.value_us)
            .then_with(|| a.task_id.cmp(&b.task_id))
    });
    slowest.truncate(10);
    Quantiles {
        n,
        p50: nearest_rank(&sorted, 50, 100),
        p95: nearest_rank(&sorted, 95, 100),
        p99: nearest_rank(&sorted, 99, 100),
        p99_9: nearest_rank(&sorted, 999, 1000),
        min: sorted.first().copied(),
        max: sorted.last().copied(),
        mean_us: Some((mean * 1000.0).round() / 1000.0),
        ge_1ms: sorted.iter().filter(|value| **value >= 1000).count() as u64,
        ge_5ms: sorted.iter().filter(|value| **value >= 5000).count() as u64,
        ge_10ms: sorted.iter().filter(|value| **value >= 10000).count() as u64,
        slowest,
    }
}

fn value_pairs<F: Fn(&Sample) -> Option<u64>>(rows: &[&Sample], get: F) -> Vec<(u64, String)> {
    rows.iter()
        .filter_map(|row| get(row).map(|value| (value, row.task_id.clone())))
        .collect()
}

/// How many rows of a class actually contributed to one metric's quantiles.
/// Defined for any value of `tasks`; never changes the nearest-rank denominator.
#[derive(Clone, Debug, Default, Serialize)]
struct MetricCoverage {
    present: usize,
    missing: usize,
}

fn metric_coverage(tasks: usize, quantiles: &Quantiles) -> MetricCoverage {
    MetricCoverage {
        present: quantiles.n,
        missing: tasks.saturating_sub(quantiles.n),
    }
}

fn strict_cache_expectation(row: &Sample) -> bool {
    matches!(
        row.cache_expectation.as_deref(),
        Some("hit_required") | Some("miss_required")
    )
}

/// One row is a harness failure unless it is a completed, quiescent row with
/// its local_finish and ser timings present and no hard cache-expectation miss.
/// aborted/deliver_refused/timeout/unfinished are failures here, not green.
fn row_is_failure(row: &Sample) -> bool {
    row.outcome != "completed"
        || row.verify_ok == Some(false)
        || row.quiescence_timeout
        || !row.quiescent
        || row.local_finish_us.is_none()
        || (row.outcome == "completed" && row.ser_us.is_none())
        || (strict_cache_expectation(row) && row.cache_expected_ok == Some(false))
}

#[derive(Clone, Debug, Default, Serialize)]
struct ClassSummary {
    tasks: usize,
    completed: usize,
    non_completed: usize,
    outcomes: BTreeMap<String, usize>,
    coverage: BTreeMap<String, MetricCoverage>,
    local_finish_us: Quantiles,
    ser_us: Quantiles,
    quiescent_us: Quantiles,
    prep_us: Quantiles,
    prep_inclusive_finish_us: Quantiles,
    iteration_cycle_us: Quantiles,
    first_token_us: Quantiles,
    first_action_us: Quantiles,
    ttfa_us: Quantiles,
    opportunity_ttfa_us: Quantiles,
    pair_complete_us: Quantiles,
    pair_arrival_offset_us: Quantiles,
    cache_hits: u64,
    cache_misses: u64,
    cache_inserts: u64,
    cache_evictions: u64,
    cache_hit_rate: Option<f64>,
    cache_expected_mismatches: usize,
    cache_expected_checked: usize,
    verify_failures: usize,
    quiescent_timeouts: usize,
    completed_missing_ser: usize,
    failed: bool,
    failure_reasons: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
struct RunSummary {
    schema: String,
    run_id: String,
    config: String,
    samples: usize,
    iterations: usize,
    observer_modes: Vec<String>,
    classes: BTreeMap<String, ClassSummary>,
    failed: bool,
    failure_reasons: Vec<String>,
}

fn summarize_run(rows: &[Sample], run_id: &str, config: &str) -> RunSummary {
    let mut classes = BTreeMap::new();
    let names: Vec<String> = {
        let mut set = std::collections::BTreeSet::new();
        for row in rows {
            set.insert(row.class.clone());
        }
        set.into_iter().collect()
    };
    for name in names {
        let class_rows: Vec<&Sample> = rows.iter().filter(|row| row.class == name).collect();
        let tasks = class_rows.len();
        let mut outcomes = BTreeMap::new();
        let mut completed = 0usize;
        for row in &class_rows {
            *outcomes.entry(row.outcome.clone()).or_insert(0) += 1;
            if row.outcome == "completed" {
                completed += 1;
            }
        }
        let non_completed = tasks.saturating_sub(completed);
        let local = value_pairs(&class_rows, |row| row.local_finish_us);
        let serialization = value_pairs(&class_rows, |row| row.ser_us);
        let quiet = value_pairs(&class_rows, |row| row.quiescent_us);
        let prep = value_pairs(&class_rows, |row| row.prep_us);
        let prep_inclusive = value_pairs(&class_rows, |row| row.prep_inclusive_finish_us);
        let cycle = value_pairs(&class_rows, |row| row.iteration_cycle_us);
        let first_token = value_pairs(&class_rows, |row| row.first_token_us);
        let first_action = value_pairs(&class_rows, |row| row.first_action_us);
        let ttfa = value_pairs(&class_rows, |row| row.ttfa_us);
        let opportunity_ttfa = value_pairs(&class_rows, |row| row.opportunity_ttfa_us);
        let pair_complete = value_pairs(&class_rows, |row| row.pair_complete_us);
        let pair_arrival = value_pairs(&class_rows, |row| row.pair_arrival_offset_us);
        let local_finish_us = quantiles(&local);
        let ser_us = quantiles(&serialization);
        let quiescent_us = quantiles(&quiet);
        let prep_us = quantiles(&prep);
        let prep_inclusive_finish_us = quantiles(&prep_inclusive);
        let iteration_cycle_us = quantiles(&cycle);
        let first_token_us = quantiles(&first_token);
        let first_action_us = quantiles(&first_action);
        let ttfa_us = quantiles(&ttfa);
        let opportunity_ttfa_us = quantiles(&opportunity_ttfa);
        let pair_complete_us = quantiles(&pair_complete);
        let pair_arrival_offset_us = quantiles(&pair_arrival);
        let coverage: BTreeMap<String, MetricCoverage> = BTreeMap::from([
            (
                "local_finish_us".into(),
                metric_coverage(tasks, &local_finish_us),
            ),
            ("ser_us".into(), metric_coverage(tasks, &ser_us)),
            ("quiescent_us".into(), metric_coverage(tasks, &quiescent_us)),
            ("prep_us".into(), metric_coverage(tasks, &prep_us)),
            (
                "prep_inclusive_finish_us".into(),
                metric_coverage(tasks, &prep_inclusive_finish_us),
            ),
            (
                "iteration_cycle_us".into(),
                metric_coverage(tasks, &iteration_cycle_us),
            ),
            (
                "first_token_us".into(),
                metric_coverage(tasks, &first_token_us),
            ),
            (
                "first_action_us".into(),
                metric_coverage(tasks, &first_action_us),
            ),
            ("ttfa_us".into(), metric_coverage(tasks, &ttfa_us)),
            (
                "opportunity_ttfa_us".into(),
                metric_coverage(tasks, &opportunity_ttfa_us),
            ),
            (
                "pair_complete_us".into(),
                metric_coverage(tasks, &pair_complete_us),
            ),
            (
                "pair_arrival_offset_us".into(),
                metric_coverage(tasks, &pair_arrival_offset_us),
            ),
        ]);
        let eligible: Vec<&&Sample> = class_rows.iter().filter(|row| row.cache_eligible).collect();
        let cache_hits: u64 = eligible.iter().map(|row| row.cache_hits_delta).sum();
        let cache_misses: u64 = eligible.iter().map(|row| row.cache_misses_delta).sum();
        let cache_inserts: u64 = eligible.iter().map(|row| row.cache_inserts_delta).sum();
        let cache_evictions: u64 = eligible.iter().map(|row| row.cache_evictions_delta).sum();
        // Only explicit hit_required / miss_required rows are strict checks.
        // Dynamic T1/T5-hit rows on the real clock and legacy v1 rows without
        // cache_expectation stay descriptive and never fail the run here.
        let cache_expected_checked: usize = eligible
            .iter()
            .filter(|row| {
                matches!(
                    row.cache_expectation.as_deref(),
                    Some("hit_required") | Some("miss_required")
                )
            })
            .count();
        let cache_expected_mismatches: usize = eligible
            .iter()
            .filter(|row| {
                matches!(
                    row.cache_expectation.as_deref(),
                    Some("hit_required") | Some("miss_required")
                ) && row.cache_expected_ok == Some(false)
            })
            .count();
        let verify_failures: usize = class_rows
            .iter()
            .filter(|row| row.verify_ok == Some(false))
            .count();
        let quiescent_timeouts: usize = class_rows
            .iter()
            .filter(|row| row.quiescence_timeout || !row.quiescent)
            .count();
        let completed_missing_ser: usize = class_rows
            .iter()
            .filter(|row| row.outcome == "completed" && row.ser_us.is_none())
            .count();
        let mut failure_reasons: Vec<String> = Vec::new();
        if tasks == 0 {
            failure_reasons.push("no_samples".into());
        }
        for (outcome, count) in &outcomes {
            if outcome != "completed" {
                failure_reasons.push(format!("outcome:{outcome}={count}"));
            }
        }
        if verify_failures > 0 {
            failure_reasons.push(format!("verify_failures={verify_failures}"));
        }
        if quiescent_timeouts > 0 {
            failure_reasons.push(format!("quiescent_timeouts={quiescent_timeouts}"));
        }
        if cache_expected_mismatches > 0 {
            failure_reasons.push(format!(
                "cache_expected_mismatches={cache_expected_mismatches}"
            ));
        }
        if local_finish_us.n < tasks {
            failure_reasons.push(format!(
                "missing_local_finish={}",
                tasks - local_finish_us.n
            ));
        }
        if completed_missing_ser > 0 {
            failure_reasons.push(format!("completed_missing_ser={completed_missing_ser}"));
        }
        let failed = !failure_reasons.is_empty();
        let total_lookups = cache_hits.saturating_add(cache_misses);
        classes.insert(
            name,
            ClassSummary {
                tasks,
                completed,
                non_completed,
                outcomes,
                coverage,
                local_finish_us,
                ser_us,
                quiescent_us,
                prep_us,
                prep_inclusive_finish_us,
                iteration_cycle_us,
                first_token_us,
                first_action_us,
                ttfa_us,
                opportunity_ttfa_us,
                pair_complete_us,
                pair_arrival_offset_us,
                cache_hits,
                cache_misses,
                cache_inserts,
                cache_evictions,
                cache_hit_rate: (total_lookups > 0)
                    .then(|| cache_hits as f64 / total_lookups as f64),
                cache_expected_mismatches,
                cache_expected_checked,
                verify_failures,
                quiescent_timeouts,
                completed_missing_ser,
                failed,
                failure_reasons,
            },
        );
    }
    let mut iterations: Vec<usize> = rows.iter().map(|row| row.iteration).collect();
    iterations.sort_unstable();
    iterations.dedup();
    let mut run_failure_reasons: Vec<String> = Vec::new();
    if rows.is_empty() {
        run_failure_reasons.push("no_samples".into());
    }
    let configs: std::collections::BTreeSet<&str> =
        rows.iter().map(|row| row.config.as_str()).collect();
    if configs.len() > 1 {
        run_failure_reasons.push(format!("mixed_configs={}", configs.len()));
    }
    for (name, class) in &classes {
        for reason in &class.failure_reasons {
            run_failure_reasons.push(format!("{name}: {reason}"));
        }
    }
    let observer_modes: Vec<String> = rows
        .iter()
        .map(|row| {
            row.observer_mode
                .clone()
                .unwrap_or_else(|| "legacy_unknown".into())
        })
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    RunSummary {
        schema: "gperf-summary-v2".into(),
        run_id: run_id.into(),
        config: config.into(),
        samples: rows.len(),
        iterations: iterations.len(),
        observer_modes,
        classes,
        failed: !run_failure_reasons.is_empty(),
        failure_reasons: run_failure_reasons,
    }
}

#[derive(Clone, Debug, Default, Serialize)]
struct Spread3 {
    min: Option<u64>,
    median: Option<f64>,
    max: Option<u64>,
}

#[derive(Clone, Debug, Default, Serialize)]
struct MetricSpread {
    p50: Spread3,
    p95: Spread3,
    p99: Spread3,
    p99_9: Spread3,
}

#[derive(Clone, Debug, Default, Serialize)]
struct ClassSpread {
    local_finish_us: MetricSpread,
    ser_us: MetricSpread,
    quiescent_us: MetricSpread,
}

fn spread3(values: &[u64]) -> Spread3 {
    if values.is_empty() {
        return Spread3::default();
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let n = sorted.len();
    let median = if n % 2 == 1 {
        sorted[n / 2] as f64
    } else {
        (sorted[n / 2 - 1] as f64 + sorted[n / 2] as f64) / 2.0
    };
    Spread3 {
        min: sorted.first().copied(),
        median: Some(median),
        max: sorted.last().copied(),
    }
}

fn metric_spread(runs: &[RunSummary], class: &str, metric: &str) -> MetricSpread {
    let pick = |run: &RunSummary, quantile: &str| -> Option<u64> {
        let class = run.classes.get(class)?;
        let quantiles = match metric {
            "local_finish_us" => &class.local_finish_us,
            "ser_us" => &class.ser_us,
            _ => &class.quiescent_us,
        };
        match quantile {
            "p50" => quantiles.p50,
            "p95" => quantiles.p95,
            "p99" => quantiles.p99,
            _ => quantiles.p99_9,
        }
    };
    let spread = |quantile: &str| -> Spread3 {
        let values: Vec<u64> = runs.iter().filter_map(|run| pick(run, quantile)).collect();
        spread3(&values)
    };
    MetricSpread {
        p50: spread("p50"),
        p95: spread("p95"),
        p99: spread("p99"),
        p99_9: spread("p99_9"),
    }
}

fn run_spread(runs: &[RunSummary]) -> BTreeMap<String, ClassSpread> {
    let mut classes = std::collections::BTreeSet::new();
    for run in runs {
        for name in run.classes.keys() {
            classes.insert(name.clone());
        }
    }
    let mut out = BTreeMap::new();
    for name in classes {
        out.insert(
            name.clone(),
            ClassSpread {
                local_finish_us: metric_spread(runs, &name, "local_finish_us"),
                ser_us: metric_spread(runs, &name, "ser_us"),
                quiescent_us: metric_spread(runs, &name, "quiescent_us"),
            },
        );
    }
    out
}

fn read_samples(files: &[PathBuf]) -> Result<Vec<Sample>, String> {
    let mut rows = Vec::new();
    for path in files {
        let file = File::open(path).map_err(|error| format!("open {}: {error}", path.display()))?;
        for (index, line) in BufReader::new(file).lines().enumerate() {
            let line =
                line.map_err(|error| format!("{}:{}: {error}", path.display(), index + 1))?;
            if line.trim().is_empty() {
                continue;
            }
            let row: Sample = serde_json::from_str(&line).map_err(|error| {
                format!(
                    "{}:{}: invalid sample JSON: {error}",
                    path.display(),
                    index + 1
                )
            })?;
            rows.push(row);
        }
    }
    Ok(rows)
}

#[derive(Clone, Debug, Serialize)]
struct OfflineSummary {
    schema: String,
    files: Vec<String>,
    runs: Vec<RunSummary>,
    pooled: RunSummary,
    run_spread: BTreeMap<String, ClassSpread>,
    failed: bool,
}

fn summarize_files(files: &[PathBuf]) -> Result<OfflineSummary, String> {
    let rows = read_samples(files)?;
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<Sample>> = HashMap::new();
    for row in rows {
        if !groups.contains_key(&row.run_id) {
            order.push(row.run_id.clone());
        }
        groups.entry(row.run_id.clone()).or_default().push(row);
    }
    let mut runs = Vec::new();
    for run_id in &order {
        let group = &groups[run_id];
        let config = group
            .first()
            .map(|row| row.config.clone())
            .unwrap_or_default();
        runs.push(summarize_run(group, run_id, &config));
    }
    let mut pooled_rows = Vec::new();
    for run_id in &order {
        pooled_rows.extend(groups[run_id].iter().cloned());
    }
    let pooled = summarize_run(&pooled_rows, "pooled", "all");
    let spread = run_spread(&runs);
    let failed = runs.is_empty() || runs.iter().any(|run| run.failed);
    Ok(OfflineSummary {
        schema: "gperf-offline-summary-v2".into(),
        files: files
            .iter()
            .map(|path| path.display().to_string())
            .collect(),
        runs,
        pooled,
        run_spread: spread,
        failed,
    })
}

// ---- run orchestration ----

fn env_snapshot() -> Value {
    let mut map = serde_json::Map::new();
    for name in [
        "COMPUTERNAME",
        "PROCESSOR_IDENTIFIER",
        "PROCESSOR_ARCHITECTURE",
        "NUMBER_OF_PROCESSORS",
        "OS",
        "CARGO_TARGET_DIR",
        "RUSTFLAGS",
        "RUSTUP_TOOLCHAIN",
        "GPERF_GIT_SHA",
    ] {
        if let Ok(value) = std::env::var(name) {
            map.insert(name.to_owned(), Value::String(value));
        }
    }
    Value::Object(map)
}

fn git_output(args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn transport_stats_json(stats: &hyperreactor_kernel::transport::TransportStats) -> Value {
    json!({
        "requests": stats.requests,
        "completed": stats.completed,
        "failed": stats.failed,
        "cancelled": stats.cancelled,
        "lanes_created": stats.lanes_created,
        "lanes_reused": stats.lanes_reused,
        "lanes_discarded": stats.lanes_discarded,
        "cache_hits": stats.cache_hits,
        "cache_misses": stats.cache_misses,
        "cache_inserts": stats.cache_inserts,
        "cache_evictions": stats.cache_evictions,
        "in_flight": stats.in_flight,
        "lanes_busy": stats.lanes_busy,
    })
}

fn exit_code_for_rows(rows: &[Sample]) -> i32 {
    if rows.is_empty() || rows.iter().any(row_is_failure) {
        1
    } else {
        0
    }
}

fn run_pilot(opts: &Options) -> Result<i32, String> {
    let config = opts.config;
    let warmup = opts.warmup.unwrap_or_else(|| config.default_warmup());
    let images = config.images();
    let paired = config.paired();
    let observer_mode = opts.resolved_observer_mode();
    if observer_mode == ObserverMode::Lean && (opts.events.is_some() || opts.stage_probe.is_some())
    {
        return Err("--events/--stage-probe require --observer-mode full".into());
    }
    let timeout = Duration::from_millis(opts.timeout_ms);
    let created_at_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    let run_id = opts.run_id.clone().unwrap_or_else(|| {
        format!(
            "{}-{}-{}",
            config.label(),
            created_at_unix_ms,
            std::process::id()
        )
    });
    let git_sha = std::env::var("GPERF_GIT_SHA")
        .ok()
        .or_else(|| git_output(&["rev-parse", "HEAD"]));
    let git_dirty = git_output(&["status", "--porcelain"]).map(|text| !text.is_empty());
    let proc_start = proc_sample();
    let probe = Probe::new(true);
    let fixture_prepare_started = probe.now_us();

    let prepared = perf::prepared_images(images, 1280, 720, 90);
    let expected_urls: Arc<Vec<String>> =
        Arc::new(prepared.iter().map(|image| image.url.clone()).collect());
    let expected_min_body: usize = expected_urls.iter().map(String::len).sum();
    let fixture_prepare_us = probe.now_us().saturating_sub(fixture_prepare_started);
    let host_setup_started = probe.now_us();
    let primary_marker = format!("gperf:{}:{}", config.label(), config.primary_class());
    let primary_text = if images > 0 {
        format!("{primary_marker}: look at the screen")
    } else {
        format!("{primary_marker}: ping")
    };
    let light_marker = paired.then(|| format!("gperf:{}:light", config.label()));
    let light_text = light_marker
        .as_ref()
        .map(|marker| format!("{marker}: ping"));
    let recorder = Arc::new(RecorderSpec {
        probe: probe.clone(),
        primary_marker,
        primary_class: config.primary_class(),
        light_marker,
        expected_urls,
        expected_min_body,
        verify: opts.verify,
        opens: Mutex::new(Vec::new()),
        fallback_scans: AtomicU64::new(0),
        dump_dir: std::env::var("GPERF_DUMP_DIR").ok().map(PathBuf::from),
    });

    let provider = ProviderConfig {
        name: "probe".to_owned(),
        endpoint: "record-only".to_owned(),
        ..ProviderConfig::deepseek_official()
    };
    let factory_recorder = recorder.clone();
    let http = HttpTransport::with_backend(
        provider.clone(),
        "offline",
        Arc::new(move || {
            Box::new(Recorder {
                spec: factory_recorder.clone(),
            })
        }),
    );
    let bus_capacity = opts.bus_capacity.unwrap_or_else(|| {
        ((opts.count + warmup).saturating_mul(64))
            .saturating_add(8192)
            .max(65536)
    });
    let bus = EventBus::new(bus_capacity);
    let mut deps = HostDeps::new(Arc::new(TimedDevice::recording(probe.clone())));
    deps.clock = Arc::new(Timer(probe.clone()));
    deps.bus = bus.clone();
    let http_model: Arc<dyn ModelTransport + Send + Sync> = Arc::new(http.clone());
    deps.model = Some(if opts.router {
        Arc::new(ModelRouter::new(vec![ModelRoute::new(
            provider,
            ModelCapabilities::legacy(),
            http_model,
        )]))
    } else {
        http_model
    });
    let mut host_config = HostConfig::default();
    host_config.concurrency.slots = 4;
    host_config.tools.enabled = false;
    let mut host = Host::new(host_config, deps);
    let stop = host.stop_handle();
    let observer = Arc::new(Observer::new(probe.clone(), stop.clone(), observer_mode));
    let observer_callback = observer.clone();
    bus.add_observer(EventObserver::new(move |event| {
        observer_callback.on_event(event)
    }));

    let initial = Instant::now() + Duration::from_secs(15);
    let (scene_ok, _) = pump_until(&mut host, &probe, &stop, initial, None, |host| {
        host.scene().observed
    });
    if !scene_ok {
        return Err("host scene did not become observed within 15 s".into());
    }

    let feeds = if images > 0 {
        vec![perf::latest_feed(0)]
    } else {
        Vec::new()
    };
    let mut heavy = perf::model_trigger(
        None,
        "bench",
        Protocol::Functions,
        "bench-model",
        feeds,
        1,
        &primary_text,
    );
    heavy.inference.provider = Some("probe".into());
    let heavy_handle = host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(heavy),
            probe.now_us(),
        )
        .map_err(|error| format!("register primary trigger: {error:?}"))?;
    let light_handle = if let Some(text) = &light_text {
        let mut light = perf::model_trigger(
            None,
            "light",
            Protocol::Functions,
            "bench-model",
            Vec::new(),
            1,
            text,
        );
        light.inference.provider = Some("probe".into());
        Some(
            host.register(
                1,
                Ring::Reactor,
                Rights::ALL,
                Arc::new(light),
                probe.now_us(),
            )
            .map_err(|error| format!("register light trigger: {error:?}"))?,
        )
    } else {
        None
    };
    if images > 0 && !config.force_miss() {
        host.stage_for_live(perf::staged_block(prepared.clone(), probe.now_us()));
    }
    let host_setup_us = probe.now_us().saturating_sub(host_setup_started);

    let mut bench = Bench {
        h: host,
        p: probe.clone(),
        stop,
        observer: observer.clone(),
        recorder: recorder.clone(),
        http: http.clone(),
        bus: bus.clone(),
        heavy: heavy_handle,
        light: light_handle,
        config,
        prepared,
        run_id: run_id.clone(),
        timeout,
        frozen_now_us: opts.freeze_host_clock.then_some(1_000_000_000),
        observer_mode,
        pair_arrival_offset_us: opts.pair_arrival_offset_us,
    };

    let mut warmup_hits = 0u64;
    let mut warmup_misses = 0u64;
    let mut warmup_evictions = 0u64;
    let mut warmup_ok = 0usize;
    for iteration in 0..warmup {
        let result = bench.execute_iteration(iteration, "warmup");
        let all_completed = result
            .samples
            .iter()
            .all(|sample| sample.outcome == "completed");
        let primary = result
            .samples
            .iter()
            .find(|sample| sample.class == config.primary_class());
        let cache_note = primary.and_then(|sample| {
            if config.images() > 0 {
                Some((
                    sample.cache_hits_delta,
                    sample.cache_misses_delta,
                    sample.cache_expected_ok,
                ))
            } else {
                None
            }
        });
        if !all_completed || result.stop_run {
            return Err(format!(
                "warmup iteration {iteration} failed: {:?}; {:?}",
                result
                    .samples
                    .iter()
                    .map(|s| (s.class.as_str(), s.outcome.as_str(), s.reason.as_deref()))
                    .collect::<Vec<_>>(),
                result.error
            ));
        }
        if let Some((hits, misses, expected)) = cache_note {
            warmup_hits += hits;
            warmup_misses += misses;
            if config.expects_miss() && expected != Some(true) {
                return Err(format!(
                    "warmup iteration {iteration} did not confirm a forced cache miss (hits={hits} misses={misses} expected={expected:?})"
                ));
            }
            for sample in &result.samples {
                warmup_evictions += sample.cache_evictions_delta;
            }
        }
        warmup_ok += 1;
    }
    let warmup_hit_confirmed = config.expects_hit() && warmup_hits > 0;

    let raw_file = File::create(&opts.raw)
        .map_err(|error| format!("create raw {}: {error}", opts.raw.display()))?;
    let mut raw_writer = BufWriter::new(raw_file);
    let mut measured_rows: Vec<Sample> = Vec::new();
    let mut harness_abort: Option<String> = None;
    let mut stage_rows: Vec<StageProbeRow> = Vec::new();
    for iteration in 0..opts.count {
        let event_cursor = bench.observer.event_log_len();
        let result = bench.execute_iteration(iteration, "measured");
        for sample in &result.samples {
            measured_rows.push(sample.clone());
            serde_json::to_writer(&mut raw_writer, sample)
                .map_err(|error| format!("write raw JSONL: {error}"))?;
            raw_writer
                .write_all(b"\n")
                .map_err(|error| format!("write raw JSONL: {error}"))?;
        }
        raw_writer
            .flush()
            .map_err(|error| format!("flush raw JSONL: {error}"))?;
        if opts.stage_probe.is_some()
            && let Some(primary) = result
                .samples
                .iter()
                .find(|sample| sample.class == config.primary_class())
        {
            let started_heavy = primary.started_us;
            let started_light = result
                .samples
                .iter()
                .find(|sample| sample.class == "light")
                .map(|sample| sample.started_us);
            let events = bench.observer.events_since(event_cursor);
            let stages = events
                .iter()
                .map(|event| StageStamp {
                    seq: event.seq,
                    kind: event.kind.clone(),
                    real_us: event.real_us,
                    rel_heavy_us: event.real_us as i64 - started_heavy as i64,
                    rel_light_us: started_light.map(|light| event.real_us as i64 - light as i64),
                    trigger: event.trigger.clone(),
                    round: event.round,
                    outcome: event.outcome.clone(),
                })
                .collect();
            stage_rows.push(StageProbeRow {
                schema: "gperf-stage-probe-v1".into(),
                run_id: run_id.clone(),
                config: config.label().into(),
                iteration,
                phase: "measured".into(),
                prep_started_us: primary.prep_started_us,
                started_heavy_us: started_heavy,
                started_light_us: started_light,
                quiescent_at_us: primary.quiescent_at_us,
                stages,
            });
        }
        if result.stop_run {
            harness_abort = result.error;
            break;
        }
    }
    raw_writer
        .flush()
        .map_err(|error| format!("flush raw JSONL: {error}"))?;
    drop(raw_writer);

    // Diagnostic stage probe: buffered rows are written after the measured
    // loop, so file I/O never sits inside a timed interval.
    let mut stage_probe_rows_written = 0usize;
    if let Some(path) = &opts.stage_probe {
        let file = File::create(path)
            .map_err(|error| format!("create stage probe {}: {error}", path.display()))?;
        let mut writer = BufWriter::new(file);
        for row in &stage_rows {
            serde_json::to_writer(&mut writer, row)
                .map_err(|error| format!("write stage probe: {error}"))?;
            writer
                .write_all(b"\n")
                .map_err(|error| format!("write stage probe: {error}"))?;
        }
        writer
            .flush()
            .map_err(|error| format!("flush stage probe: {error}"))?;
        stage_probe_rows_written = stage_rows.len();
    }

    // Shutdown and drop are measured separately from every task sample.
    let shutdown_start = Instant::now();
    bench.h.shutdown();
    let shutdown_call_us = shutdown_start.elapsed().as_micros() as u64;
    let drop_start = Instant::now();
    drop(bench.h);
    let host_drop_us = drop_start.elapsed().as_micros() as u64;
    let run_wall_us = bench.p.now_us();
    let proc_end = proc_sample();
    let http_drop_start = Instant::now();
    let http_final_stats = bench.http.stats();
    drop(bench.http);
    let transport_drop_us = http_drop_start.elapsed().as_micros() as u64;
    let bus_stats = bench.bus.stats();
    let observer_events = bench.observer.total_events();
    let observer_event_log_records = bench.observer.event_log_len();
    let fallback_scans = bench.recorder.fallback_scans.load(Ordering::Relaxed);

    if let Some(events_path) = &opts.events {
        let file = File::create(events_path)
            .map_err(|error| format!("create events {}: {error}", events_path.display()))?;
        let mut writer = BufWriter::new(file);
        for event in bench.observer.all_events() {
            serde_json::to_writer(&mut writer, &event)
                .map_err(|error| format!("write events: {error}"))?;
            writer
                .write_all(b"\n")
                .map_err(|error| format!("write events: {error}"))?;
        }
        writer
            .flush()
            .map_err(|error| format!("flush events: {error}"))?;
    }

    let rows_expected = opts.count.saturating_mul(if paired { 2 } else { 1 });
    let row_count_ok = measured_rows.len() == rows_expected;
    let mut exit_code = exit_code_for_rows(&measured_rows);
    if !row_count_ok || harness_abort.is_some() {
        exit_code = 1;
    }
    let rows_failed = measured_rows
        .iter()
        .filter(|row| row_is_failure(row))
        .count();
    let first_action_present = measured_rows
        .iter()
        .filter(|row| row.first_action_us.is_some())
        .count();
    let ttfa_present = measured_rows
        .iter()
        .filter(|row| row.ttfa_us.is_some())
        .count();
    let meta = json!({
        "schema": "gperf-run-meta-v2",
        "run_id": run_id,
        "config": config.label(),
        "created_at_unix_ms": created_at_unix_ms,
        "argv": std::env::args().collect::<Vec<_>>(),
        "count_requested": opts.count,
        "count_measured": measured_rows.iter().filter(|row| row.class == config.primary_class()).count(),
        "warmup_iterations": warmup,
        "warmup_completed": warmup_ok,
        "warmup_hit_confirmed": warmup_hit_confirmed,
        "warmup_primary_cache_hits": warmup_hits,
        "warmup_primary_cache_misses": warmup_misses,
        "warmup_cache_evictions_sum": warmup_evictions,
        "router": opts.router,
        "verify": opts.verify,
        "freeze_host_clock": opts.freeze_host_clock,
        "observer_mode": observer_mode.as_str(),
        "observer_mode_requested": opts.observer_mode.as_str(),
        "fixture_prepare_us": fixture_prepare_us,
        "host_setup_us": host_setup_us,
        "hot_arm_eligible": opts.freeze_host_clock && config.expects_hit() && warmup_hit_confirmed,
        "stage_probe": opts.stage_probe.as_ref().map(|path| path.display().to_string()),
        "stage_probe_rows": stage_probe_rows_written,
        "pair_arrival_offset_us": opts.pair_arrival_offset_us,
        "rows_expected": rows_expected,
        "rows_measured": measured_rows.len(),
        "row_count_ok": row_count_ok,
        "rows_failed": rows_failed,
        "exit_code": exit_code,
        "first_action_present": first_action_present,
        "ttfa_present": ttfa_present,
        "git_sha": git_sha,
        "git_dirty": git_dirty,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "family": std::env::consts::FAMILY,
        "available_parallelism": std::thread::available_parallelism().map(|n| n.get()).ok(),
        "env": env_snapshot(),
        "bus_capacity": bus_capacity,
        "bus": {
            "dropped": bus_stats.dropped,
            "retained": bus_stats.retained,
            "emitted": bus_stats.emitted,
            "latest_seq": bus_stats.latest_seq,
            "capacity": bus_stats.capacity,
        },
        "observed_events": observer_events,
        "observer_event_log_records": observer_event_log_records,
        "recorder_fallback_full_scans": fallback_scans,
        "raw": opts.raw.display().to_string(),
        "shutdown_call_us": shutdown_call_us,
        "host_drop_us": host_drop_us,
        "transport_drop_us": transport_drop_us,
        "run_wall_us": run_wall_us,
        "proc_start": proc_start,
        "proc_end": proc_end,
        "proc_delta": proc_delta_json(&proc_start, &proc_end),
        "transport_final": transport_stats_json(&http_final_stats),
        "harness_abort": harness_abort,
        "quiescence_timeouts": measured_rows
            .iter()
            .filter(|row| row.quiescence_timeout || !row.quiescent)
            .count(),
        "notes": [
            "Primary metric is T_local_finish = observer real timestamp at round.finished/round.aborted event minus the real time just before that leg Host::deliver call (includes serialization and completion to terminal, includes whatever observer mode does inside that interval).",
            "T_ser is Recorder.open real time minus the same start; it covers worker dispatch, admission/lane wait, cache lookup/encode and body handoff, not model or network.",
            "T_quiescent is the first observed real time with empty Host rounds, zero bridge outstanding requests, transport in_flight=0 and lanes_busy=0, and archive writes ready; it is observed after the terminal event by direct HttpTransport::wait_quiescent + ArchiveHost::await_writes calls and host steps, with one shared safety deadline.",
            "Quiescence waiting never sleeps for a fixed interval. durations are recorded in quiescence_waits (transport_idle_us, archive_visible_us, host_stop_us, calls, sequence); a deadline expiry records quiescent=false/quiescence_timeout=true, keeps the sample, and makes the process exit 1.",
            "Waiting for the terminal event uses the host StopHandle notification with the same shared deadline; fixed sleep is not part of any task timestamp.",
            "prep_us = started_us - prep_started_us covers per-iteration force_miss staging, open-counter reset and stat snapshots; prep_inclusive_finish_us explicitly includes prep through terminal and iteration_cycle_us covers prep through quiescence. One-time run costs are in meta fixture_prepare_us and host_setup_us; run_wall_us covers Probe creation through Host drop. T5 pair_arrival_offset_us is light.started-heavy.started, pair_arrival_planned_offset_us is the requested minimum, pair_complete_us is first arrival to both terminals; T5 remains a closed-loop sequential pair, not proof of simultaneous arrival.",
            "first_token_us/first_action_us are observer real timestamps of round.first_token/round.first_action minus the leg start. ttfa_us/opportunity_ttfa_us come from round.timeline kernel host-clock anchors and only when the host clock is not frozen and a first action exists. The DONE_SSE backend has no tokens/action, so these are null; they are not inferred. This is a local harness measure, never Provider TTFA.",
            "observer_mode lean skips EventLog allocation and irrelevant events before any clock read/mutex; full records every event for --events/--stage-probe diagnostics. Lean and full numbers are different instruments and must not be mixed. --stage-probe is harness-observable EventObserver stage stamps, not internal kernel-function probes.",
            "Summary failed/failure_reasons cover any non-completed outcome (aborted/deliver_refused/timeout/unfinished), verify failure, quiescent timeout, missing local_finish, completed row missing ser, and strict cache expectation mismatch (hit_required/miss_required). Metric coverage records present/missing per class and quantile n is the metric denominator, not tasks. Failed rows stay in raw and denominator.",
            "This is pilot/diagnostic data only: no GPU, no cloud, no network, no real model; it is not evidence that P99<1ms is met. Formal 5-process x 10k runs remain required.",
            "Classes come from trigger handle and a unique prompt marker, not body length. A marker outside the first 512 body bytes triggers a counted full-body scan (recorder_fallback_full_scans).",
        ],
    });
    if let Some(meta_path) = &opts.meta {
        let file = File::create(meta_path)
            .map_err(|error| format!("create meta {}: {error}", meta_path.display()))?;
        serde_json::to_writer_pretty(BufWriter::new(file), &meta)
            .map_err(|error| format!("write meta: {error}"))?;
    }

    let offline = summarize_files(std::slice::from_ref(&opts.raw))?;
    let offline_json = serde_json::to_value(&offline)
        .map_err(|error| format!("summary serialization: {error}"))?;
    let summary_json = json!({ "offline": offline_json, "meta": meta });
    if let Some(summary_path) = &opts.summary {
        let file = File::create(summary_path)
            .map_err(|error| format!("create summary {}: {error}", summary_path.display()))?;
        serde_json::to_writer_pretty(BufWriter::new(file), &summary_json)
            .map_err(|error| format!("write summary: {error}"))?;
    } else {
        println!(
            "{}",
            serde_json::to_string_pretty(&summary_json).map_err(|error| error.to_string())?
        );
    }
    if let Some(reason) = &harness_abort {
        eprintln!("run stopped at harness timeout: {reason}");
    }
    Ok(exit_code)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty()
        || (args.iter().any(|arg| arg == "--help" || arg == "-h")
            && !args.iter().any(|arg| arg == "--summarize"))
    {
        println!("{}", usage());
        return;
    }
    if args.first().is_some_and(|arg| arg == "--summarize") {
        let mut files = Vec::new();
        let mut out = None;
        let mut i = 1;
        while i < args.len() {
            match args[i].as_str() {
                "--out" => {
                    i += 1;
                    match args.get(i) {
                        Some(path) => out = Some(PathBuf::from(path)),
                        None => {
                            eprintln!("missing value for --out");
                            std::process::exit(2);
                        }
                    }
                }
                other if other.starts_with("--") => {
                    eprintln!("unknown summarize argument: {other}");
                    std::process::exit(2);
                }
                other => files.push(PathBuf::from(other)),
            }
            i += 1;
        }
        if files.is_empty() {
            eprintln!("--summarize needs at least one raw JSONL file");
            std::process::exit(2);
        }
        match summarize_files(&files) {
            Ok(summary) => {
                let text = serde_json::to_string_pretty(&summary)
                    .unwrap_or_else(|error| error.to_string());
                if let Some(path) = out {
                    if let Err(error) = std::fs::write(&path, text) {
                        eprintln!("write {}: {error}", path.display());
                        std::process::exit(1);
                    }
                } else {
                    println!("{text}");
                }
                if summary.failed {
                    std::process::exit(1);
                }
            }
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(2);
            }
        }
        return;
    }
    let options = match parse_run(&args) {
        Ok(options) => options,
        Err(error) if error == "__HELP__" => {
            println!("{}", usage());
            return;
        }
        Err(error) => {
            eprintln!("{error}\n\n{}", usage());
            std::process::exit(2);
        }
    };
    match run_pilot(&options) {
        Ok(0) => {}
        Ok(_) => std::process::exit(1),
        Err(error) => {
            eprintln!("bench_gperf: {error}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod harness_contract_tests {
    use super::*;

    fn clean_sample(class: &str, local_us: u64, ser_us: u64) -> Sample {
        let mut sample = Sample::default();
        sample.schema = "gperf-sample-v2".into();
        sample.run_id = "run-1".into();
        sample.config = "T1".into();
        sample.phase = "measured".into();
        sample.iteration = 0;
        sample.task_id = format!("T1-000000-{class}");
        sample.class = class.into();
        sample.expected_images = if class == "light" { 0 } else { 8 };
        sample.cache_eligible = class != "light";
        sample.outcome = "completed".into();
        sample.started_us = 1_000;
        sample.finished_us = Some(1_000 + local_us);
        sample.local_finish_us = Some(local_us);
        sample.ser_us = Some(ser_us);
        sample.quiescent_at_us = Some(1_000 + local_us + 20);
        sample.quiescent_us = Some(local_us + 20);
        sample.quiescent = true;
        sample.prep_started_us = Some(990);
        sample.prep_us = Some(10);
        sample.prep_inclusive_finish_us = Some(local_us + 10);
        sample.iteration_cycle_us = Some(local_us + 30);
        sample.observer_mode = Some("lean".into());
        sample.cache_expectation = Some("dynamic".into());
        sample
    }

    fn parse_cli(extra: &[&str]) -> Result<Options, String> {
        let mut values = vec!["--config", "T1", "--raw", "run.jsonl"];
        values.extend_from_slice(extra);
        parse_run(
            &values
                .iter()
                .map(|value| value.to_string())
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn exit_code_is_nonzero_for_every_failure_kind() {
        assert_eq!(exit_code_for_rows(&[clean_sample("heavy", 100, 50)]), 0);
        assert_eq!(exit_code_for_rows(&[]), 1);

        let mut aborted = clean_sample("heavy", 100, 50);
        aborted.outcome = "aborted".into();
        aborted.reason = Some("cancelled".into());
        assert_eq!(exit_code_for_rows(&[aborted]), 1);

        let mut refused = clean_sample("heavy", 100, 50);
        refused.outcome = "deliver_refused".into();
        refused.local_finish_us = None;
        refused.ser_us = None;
        assert_eq!(exit_code_for_rows(&[refused]), 1);

        for outcome in ["timeout", "unfinished"] {
            let mut row = clean_sample("heavy", 100, 50);
            row.outcome = outcome.into();
            assert_eq!(exit_code_for_rows(&[row]), 1, "{outcome}");
        }

        let mut unclean = clean_sample("heavy", 100, 50);
        unclean.quiescent = false;
        unclean.quiescence_timeout = true;
        assert_eq!(exit_code_for_rows(&[unclean]), 1);

        let mut missing_local = clean_sample("heavy", 100, 50);
        missing_local.local_finish_us = None;
        assert_eq!(exit_code_for_rows(&[missing_local]), 1);

        let mut missing_ser = clean_sample("heavy", 100, 50);
        missing_ser.ser_us = None;
        assert_eq!(exit_code_for_rows(&[missing_ser]), 1);

        let mut strict_miss = clean_sample("heavy", 100, 50);
        strict_miss.cache_expectation = Some("hit_required".into());
        strict_miss.cache_expected_ok = Some(false);
        assert_eq!(exit_code_for_rows(&[strict_miss]), 1);

        let mut dynamic = clean_sample("heavy", 100, 50);
        dynamic.cache_expectation = Some("dynamic".into());
        dynamic.cache_expected_ok = None;
        assert_eq!(exit_code_for_rows(&[dynamic]), 0);

        // v1 raw had no cache_expectation; its old cache_expected_ok=false was
        // only a hint for real-clock T1 and stays non-fatal here.
        let mut legacy_hint = clean_sample("heavy", 100, 50);
        legacy_hint.cache_expectation = None;
        legacy_hint.cache_expected_ok = Some(false);
        assert_eq!(exit_code_for_rows(&[legacy_hint]), 0);
    }

    #[test]
    fn summary_exposes_metric_denominators_and_failures() {
        let mut second = clean_sample("heavy", 200, 60);
        second.task_id = "T1-000000-heavy-b".into();
        second.ser_us = None;
        let mut third = clean_sample("heavy", 300, 45);
        third.task_id = "T1-000000-heavy-c".into();
        third.outcome = "aborted".into();
        third.reason = Some("cancelled".into());
        let rows = vec![clean_sample("heavy", 100, 40), second, third];
        let summary = summarize_run(&rows, "run-1", "T1");
        assert_eq!(summary.schema, "gperf-summary-v2");
        assert!(summary.failed);
        assert_eq!(summary.samples, 3);
        assert_eq!(summary.iterations, 1);
        assert_eq!(summary.observer_modes, vec!["lean".to_string()]);
        let class = summary.classes.get("heavy").expect("heavy class");
        assert_eq!(class.tasks, 3);
        assert_eq!(class.completed, 2);
        assert_eq!(class.non_completed, 1);
        assert_eq!(class.outcomes.get("completed"), Some(&2));
        assert_eq!(class.outcomes.get("aborted"), Some(&1));
        assert_eq!(class.local_finish_us.n, 3);
        assert_eq!(class.ser_us.n, 2);
        assert_eq!(
            class.coverage.get("local_finish_us").map(|c| c.missing),
            Some(0)
        );
        assert_eq!(class.coverage.get("ser_us").map(|c| c.missing), Some(1));
        assert_eq!(
            class.coverage.get("first_action_us").map(|c| c.present),
            Some(0)
        );
        assert_eq!(
            class.coverage.get("first_action_us").map(|c| c.missing),
            Some(3)
        );
        assert_eq!(class.first_action_us.n, 0);
        assert_eq!(class.ttfa_us.n, 0);
        assert_eq!(class.local_finish_us.p50, Some(200));
        assert_eq!(class.local_finish_us.p99, Some(300));
        assert!(class.failed);
        assert!(
            class
                .failure_reasons
                .iter()
                .any(|r| r == "outcome:aborted=1")
        );
        assert!(
            class
                .failure_reasons
                .iter()
                .any(|r| r == "completed_missing_ser=1")
        );
        assert!(
            summary
                .failure_reasons
                .iter()
                .any(|r| r.starts_with("heavy: "))
        );
    }

    #[test]
    fn missing_metric_is_visible_and_fatal_only_for_required_metric() {
        let mut row = clean_sample("heavy", 100, 50);
        row.local_finish_us = None;
        let summary = summarize_run(&[row], "run-1", "T1");
        let class = summary.classes.get("heavy").expect("heavy class");
        assert!(summary.failed);
        assert_eq!(class.local_finish_us.n, 0);
        assert_eq!(
            class.coverage.get("local_finish_us").map(|c| c.missing),
            Some(1)
        );
        assert!(
            class
                .failure_reasons
                .iter()
                .any(|r| r == "missing_local_finish=1")
        );
    }

    #[test]
    fn strict_cache_expectation_is_the_only_hard_cache_check() {
        let mut strict = clean_sample("heavy", 100, 50);
        strict.cache_expectation = Some("hit_required".into());
        strict.cache_expected_ok = Some(false);
        let summary = summarize_run(&[strict], "run-1", "T1");
        let class = summary.classes.get("heavy").expect("heavy class");
        assert!(summary.failed);
        assert_eq!(class.cache_expected_checked, 1);
        assert_eq!(class.cache_expected_mismatches, 1);

        let mut dynamic = clean_sample("heavy", 100, 50);
        dynamic.cache_expectation = Some("dynamic".into());
        dynamic.cache_expected_ok = None;
        let summary = summarize_run(&[dynamic], "run-1", "T1");
        let class = summary.classes.get("heavy").expect("heavy class");
        assert!(!summary.failed);
        assert_eq!(class.cache_expected_checked, 0);
        assert_eq!(class.cache_expected_mismatches, 0);
    }

    #[test]
    fn nearest_rank_uses_ceil_and_one_based_indexing() {
        let n = 50_000usize;
        let sorted: Vec<u64> = (1..=n as u64).collect();
        assert_eq!(nearest_rank(&sorted, 50, 100), Some(25_000));
        assert_eq!(nearest_rank(&sorted, 99, 100), Some(49_500));
        assert_eq!(nearest_rank(&sorted, 999, 1000), Some(49_950));
        assert_eq!(nearest_rank(&[], 99, 100), None);
        let quantiles = quantiles(&[(5, "a".into()), (1, "b".into()), (3, "c".into())]);
        assert_eq!(quantiles.n, 3);
        assert_eq!(quantiles.p50, Some(3));
        assert_eq!(quantiles.p99, Some(5));
        assert_eq!(quantiles.max, Some(5));
        assert_eq!(quantiles.slowest.len(), 3);
        assert_eq!(quantiles.slowest[0].value_us, 5);
    }

    #[test]
    fn old_v1_raw_defaults_new_fields_without_failing() {
        let sample = clean_sample("heavy", 100, 50);
        let mut value = serde_json::to_value(&sample).unwrap();
        let object = value.as_object_mut().unwrap();
        for key in [
            "observer_mode",
            "prep_started_us",
            "prep_us",
            "prep_inclusive_finish_us",
            "iteration_cycle_us",
            "pair_arrival_offset_us",
            "pair_complete_us",
            "pair_arrival_planned_offset_us",
            "first_token_us",
            "first_action_us",
            "ttfa_us",
            "opportunity_ttfa_us",
            "cache_expectation",
        ] {
            object.remove(key);
        }
        let old: Sample = serde_json::from_value(value).unwrap();
        assert!(old.observer_mode.is_none());
        assert!(old.prep_started_us.is_none());
        assert!(old.prep_us.is_none());
        assert!(old.first_action_us.is_none());
        assert!(old.ttfa_us.is_none());
        assert!(old.cache_expectation.is_none());
        assert_eq!(old.local_finish_us, Some(100));
        let summary = summarize_run(&[old], "run-1", "T1");
        assert!(!summary.failed, "{:?}", summary.failure_reasons);
        assert_eq!(summary.observer_modes, vec!["legacy_unknown".to_string()]);
        let class = summary.classes.get("heavy").expect("heavy class");
        assert_eq!(class.local_finish_us.n, 1);
        assert_eq!(class.prep_us.n, 0);
        assert_eq!(class.coverage.get("prep_us").map(|c| c.missing), Some(1));
    }

    #[test]
    fn cli_resolves_observer_mode_and_validates_new_options() {
        let auto = parse_cli(&[]).unwrap();
        assert_eq!(auto.resolved_observer_mode(), ObserverMode::Lean);
        let forced_full = parse_cli(&["--observer-mode", "full"]).unwrap();
        assert_eq!(forced_full.resolved_observer_mode(), ObserverMode::Full);
        let lean_alias = parse_cli(&["--lean-observer"]).unwrap();
        assert_eq!(lean_alias.resolved_observer_mode(), ObserverMode::Lean);

        let events = parse_cli(&["--events", "events.jsonl"]).unwrap();
        assert_eq!(events.resolved_observer_mode(), ObserverMode::Full);
        let stage = parse_cli(&["--stage-probe", "stages.jsonl"]).unwrap();
        assert_eq!(stage.resolved_observer_mode(), ObserverMode::Full);
        assert_eq!(
            stage.stage_probe.as_deref(),
            Some(std::path::Path::new("stages.jsonl"))
        );

        let events_error =
            parse_cli(&["--observer-mode", "lean", "--events", "e.jsonl"]).unwrap_err();
        assert!(events_error.contains("--events requires --observer-mode full"));
        let stage_error =
            parse_cli(&["--observer-mode", "lean", "--stage-probe", "s.jsonl"]).unwrap_err();
        assert!(stage_error.contains("--stage-probe requires --observer-mode full"));
        let pair_error = parse_cli(&["--pair-arrival-offset-us", "10"]).unwrap_err();
        assert!(pair_error.contains("paired config"));

        let values = [
            "--config",
            "T5-miss",
            "--raw",
            "run.jsonl",
            "--pair-arrival-offset-us",
            "250",
        ]
        .iter()
        .map(|value| value.to_string())
        .collect::<Vec<_>>();
        let paired = parse_run(&values).unwrap();
        assert_eq!(paired.resolved_observer_mode(), ObserverMode::Lean);
        assert_eq!(paired.pair_arrival_offset_us, Some(250));
    }
}
