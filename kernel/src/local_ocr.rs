//! Independent local OCR operator bridge.
//!
//! This module spawns a Python worker (tools/local_ocr/ocr_worker.py) and
//! speaks newline-delimited JSON with it. It is deliberately separate from
//! Host scheduling, Trigger configuration and authorization: an in-process
//! program body (ProgramCtx) reads the changed frame through the existing
//! change_frame() gate, hands that frame to this bridge, and publishes the
//! result through ctx.signal, which re-checks live rights and frame evidence
//! at commit.
//!
//! The bridge validates every field it returns. It never retries on CPU and
//! never retries an expired or cancelled request. The worker itself is
//! responsible for the CUDA-only policy and the per-process VRAM budget;
//! this side maps its explicit refusals (cuda_oom, vram_budget_exceeded,
//! vram_insufficient, cuda_unavailable, ...) to typed errors so callers can
//! choose an explicit fallback (for example a separately configured cloud
//! Trigger) or fail closed.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Protocol version spoken by tools/local_ocr/ocr_worker.py.
pub const OCR_PROTOCOL: u32 = 1;
const MAX_DIM: u32 = 4096;
const MAX_REGIONS: usize = 256;
const MAX_TEXT_CHARS: usize = 2048;
const STDERR_TAIL_LINES: usize = 20;

/// Parent environment names the worker child is allowed to inherit.
/// Everything else (API keys, tokens, proxies, credentials) is dropped by
/// Command::env_clear before these pairs are applied. Python import hooks
/// (PYTHONPATH, PYTHONSTARTUP, PYTHONHOME, PYTHONUSERBASE) are deliberately
/// absent; PYTHONIOENCODING/PYTHONUTF8 are appended explicitly by the bridge.
const ALLOWED_ENV: &[&str] = &[
    // Windows / Unix runtime basics (python and CUDA DLL discovery).
    "SYSTEMROOT", "SystemRoot", "WINDIR", "PATH", "PATHEXT", "TEMP", "TMP",
    "USERPROFILE", "HOMEDRIVE", "HOMEPATH", "HOME", "APPDATA", "LOCALAPPDATA",
    "PROGRAMDATA", "COMSPEC", "OS", "NUMBER_OF_PROCESSORS", "PROCESSOR_ARCHITECTURE",
    "LD_LIBRARY_PATH", "LANG", "LC_ALL", "LC_CTYPE", "TZ", "XDG_CACHE_HOME",
    // GPU / torch selection knobs. These cannot authenticate to a provider.
    "CUDA_VISIBLE_DEVICES", "CUDA_HOME", "CUDA_PATH", "CUDA_MODULE_LOADING",
    "CUDNN_HOME", "CUDNN_PATH", "NVIDIA_VISIBLE_DEVICES", "TORCH_HOME",
    "TORCH_EXTENSIONS_DIR", "PYTORCH_CUDA_ALLOC_CONF", "HF_HUB_OFFLINE", "TRANSFORMERS_OFFLINE",
];

/// Build the exact child environment from parent pairs: allowlisted runtime
/// names (and CUDA_PATH_V* variants) plus fixed UTF-8 Python settings.
fn child_environment_pairs<I>(parent: I) -> Vec<(OsString, OsString)>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    let mut out = Vec::new();
    for (key, value) in parent {
        // Windows preserves the spelling of names such as Path and SystemRoot;
        // match ASCII case-insensitively so those essentials are retained.
        let allowed = key.to_str().is_some_and(|name| {
            ALLOWED_ENV.iter().any(|allowed| name.eq_ignore_ascii_case(allowed))
                || name
                    .get(..11)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("CUDA_PATH_V"))
        });
        if allowed {
            out.push((key, value));
        }
    }
    out.push((OsString::from("PYTHONIOENCODING"), OsString::from("utf-8")));
    out.push((OsString::from("PYTHONUTF8"), OsString::from("1")));
    out
}

/// cuda or cuda:<digits>; a prefix such as cudafake:0 is not a CUDA device.
fn is_cuda_device(device: &str) -> bool {
    device == "cuda"
        || device
            .strip_prefix("cuda:")
            .is_some_and(|index| !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit()))
}

/// Wall-clock epoch milliseconds. expires_at_ms is interpreted on this clock
/// by the worker and again by OcrWorker::recognize.
pub fn wall_clock_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// How to launch and bound one OCR worker. Builders keep the defaults visible
/// (1024 MiB VRAM budget, 24 MiB frame cap, 45 s startup, 30 s request).
#[derive(Debug, Clone)]
pub struct OcrConfig {
    pub python: std::ffi::OsString,
    pub worker_script: PathBuf,
    pub model_dir: Option<PathBuf>,
    pub vram_budget_mib: u64,
    pub max_frame_bytes: usize,
    pub startup_timeout_ms: u64,
    pub request_timeout_ms: u64,
    pub max_response_bytes: usize,
    /// Extra command line arguments appended after the standard worker flags.
    /// Used by deterministic test doubles; the real worker rejects unknown flags.
    pub extra_args: Vec<String>,
}

impl OcrConfig {
    pub fn new(worker_script: impl Into<PathBuf>) -> Self {
        let python = std::env::var_os("HR_LOCAL_OCR_PYTHON").unwrap_or_else(|| "python".into());
        Self {
            python,
            worker_script: worker_script.into(),
            model_dir: None,
            vram_budget_mib: 1024,
            max_frame_bytes: 24 * 1024 * 1024,
            startup_timeout_ms: 45_000,
            request_timeout_ms: 30_000,
            max_response_bytes: 4 * 1024 * 1024,
            extra_args: Vec::new(),
        }
    }
    pub fn with_model_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.model_dir = Some(dir.into());
        self
    }
    pub fn with_vram_budget_mib(mut self, mib: u64) -> Self {
        self.vram_budget_mib = mib;
        self
    }
    pub fn with_timeouts_ms(mut self, startup_ms: u64, request_ms: u64) -> Self {
        self.startup_timeout_ms = startup_ms;
        self.request_timeout_ms = request_ms;
        self
    }
    pub fn with_extra_args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.extra_args = args.into_iter().map(Into::into).collect();
        self
    }
    pub fn python_program(mut self, python: impl Into<std::ffi::OsString>) -> Self {
        self.python = python.into();
        self
    }
}

/// One changed-region frame handed to the worker. Pixels are tightly packed
/// RGBA8 in physical pixels, exactly as StoredFrame carries an unencoded frame.
/// No path, file name or credential is attached.
#[derive(Debug, Clone, Copy)]
pub struct OcrFrame<'a> {
    pub width: u32,
    pub height: u32,
    pub rgba: &'a [u8],
}

/// One OCR request: the frame, the generation it belongs to and the wall-clock
/// instant (epoch ms, half-open) at which the result stops being usable.
#[derive(Debug, Clone, Copy)]
pub struct OcrRequest<'a> {
    pub request_id: &'a str,
    pub generation: u64,
    pub expires_at_ms: u64,
    pub frame: OcrFrame<'a>,
}

/// One recognized text region. bbox is four [x, y] points in frame pixels.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct OcrRegion {
    pub text: String,
    pub bbox: Vec<[f64; 2]>,
    pub confidence: f64,
}

/// Numeric memory report returned by the worker. Never part of a downstream
/// signal payload; kept on OcrResult for operator diagnostics and evidence.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct OcrMemory {
    pub budget_mib: u64,
    pub peak_allocated_mib: f64,
    pub allocated_mib: f64,
    pub reserved_mib: f64,
    pub free_mib: f64,
}

/// A validated, still-in-time OCR result. generation and expires_at_ms are
/// exactly the values supplied in the request and echoed by the worker.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct OcrResult {
    pub request_id: String,
    pub generation: u64,
    pub expires_at_ms: u64,
    pub width: u32,
    pub height: u32,
    pub regions: Vec<OcrRegion>,
    pub latency_ms: f64,
    pub completed_at_ms: u64,
    pub memory: OcrMemory,
}

impl OcrResult {
    /// The only shape an in-process program should hand to ctx.signal.
    /// It carries structured OCR fields and generation/expiry, no pixels, no
    /// request id, no timing internals and no local paths.
    pub fn signal_payload(&self) -> Value {
        json!({
            "kind": "ocr.result",
            "operator": "local_ocr.easyocr",
            "generation": self.generation,
            "expires_at_ms": self.expires_at_ms,
            "width": self.width,
            "height": self.height,
            "regions": self.regions,
        })
    }
}

/// What one friendly worker response amounts to.
#[derive(Debug, Clone, PartialEq)]
pub enum OcrOutcome {
    Recognized(OcrResult),
    Expired { request_id: String, generation: u64, expires_at_ms: u64, reason: String, observed_at_ms: Option<u64> },
    Refused { request_id: String, generation: u64, expires_at_ms: u64, code: String, message: String },
}

impl OcrOutcome {
    /// Typed failure code for an explicit fallback decision, if any.
    pub fn code(&self) -> Option<&str> {
        match self {
            OcrOutcome::Recognized(_) => None,
            OcrOutcome::Expired { .. } => Some("expired"),
            OcrOutcome::Refused { code, .. } => Some(code),
        }
    }
}

/// Fatal or transport-level failure. Every variant is explicit: none of them
/// means "try CPU" or "pretend OCR found no text".
#[derive(Debug, Clone, PartialEq)]
pub enum OcrError {
    CudaUnavailable { message: String },
    CpuRefused { message: String },
    VramInsufficient { budget_mib: u64, free_mib: f64 },
    VramBudgetExceeded { budget_mib: u64, observed_mib: f64 },
    CudaOom { message: String },
    ModelMissing { message: String },
    Refused { code: String, message: String },
    InvalidRequest(String),
    InvalidResponse(String),
    WorkerExited { code: Option<i32>, stderr_tail: String },
    Timeout { phase: &'static str, timeout_ms: u64 },
    Cancelled,
    SpawnFailed(String),
}

impl OcrError {
    pub fn code(&self) -> &str {
        match self {
            OcrError::CudaUnavailable { .. } => "cuda_unavailable",
            OcrError::CpuRefused { .. } => "cpu_fallback_refused",
            OcrError::VramInsufficient { .. } => "vram_insufficient",
            OcrError::VramBudgetExceeded { .. } => "vram_budget_exceeded",
            OcrError::CudaOom { .. } => "cuda_oom",
            OcrError::ModelMissing { .. } => "model_missing",
            OcrError::Refused { code, .. } => code,
            OcrError::InvalidRequest(_) => "invalid_request",
            OcrError::InvalidResponse(_) => "invalid_worker_response",
            OcrError::WorkerExited { .. } => "worker_exited",
            OcrError::Timeout { .. } => "worker_timeout",
            OcrError::Cancelled => "cancelled",
            OcrError::SpawnFailed(_) => "spawn_failed",
        }
    }

    pub fn message(&self) -> String {
        match self {
            OcrError::CudaUnavailable { message }
            | OcrError::CpuRefused { message }
            | OcrError::CudaOom { message }
            | OcrError::ModelMissing { message }
            | OcrError::Refused { message, .. } => message.clone(),
            OcrError::VramInsufficient { budget_mib, free_mib } => {
                format!("free VRAM {free_mib} MiB is below the declared budget {budget_mib} MiB")
            }
            OcrError::VramBudgetExceeded { budget_mib, observed_mib } => {
                format!("worker memory {observed_mib} MiB exceeded the budget {budget_mib} MiB")
            }
            OcrError::InvalidRequest(why) => why.clone(),
            OcrError::InvalidResponse(why) => why.clone(),
            OcrError::WorkerExited { code, stderr_tail } => {
                format!("worker exited (code {code:?}); stderr tail: {stderr_tail}")
            }
            OcrError::Timeout { phase, timeout_ms } => format!("worker timed out during {phase} after {timeout_ms} ms"),
            OcrError::Cancelled => "the OCR request was cancelled".to_owned(),
            OcrError::SpawnFailed(why) => why.clone(),
        }
    }

    /// True when the local specialist explicitly refused because of its
    /// CUDA/VRAM policy or hit a CUDA OOM. These are the cases a caller may
    /// route to an explicitly configured fallback; they are never retried on
    /// CPU silently.
    pub fn is_resource_refusal(&self) -> bool {
        matches!(
            self,
            OcrError::CudaUnavailable { .. }
                | OcrError::CpuRefused { .. }
                | OcrError::VramInsufficient { .. }
                | OcrError::VramBudgetExceeded { .. }
                | OcrError::CudaOom { .. }
        )
    }
}

fn map_worker_error(value: &Value, config: &OcrConfig) -> OcrError {
    let code = value["code"].as_str().unwrap_or("worker_refused").to_owned();
    let message = value["message"].as_str().unwrap_or("worker refused").to_owned();
    let details = &value["details"];
    match code.as_str() {
        "cuda_unavailable" => OcrError::CudaUnavailable { message },
        "vram_insufficient" => OcrError::VramInsufficient {
            budget_mib: details["budget_mib"].as_u64().unwrap_or(config.vram_budget_mib),
            free_mib: details["free_mib"].as_f64().unwrap_or(0.0),
        },
        "vram_budget_exceeded" => OcrError::VramBudgetExceeded {
            budget_mib: details["budget_mib"].as_u64().unwrap_or(config.vram_budget_mib),
            observed_mib: details["observed_mib"].as_f64().unwrap_or(0.0),
        },
        "cuda_oom" => OcrError::CudaOom { message },
        "model_missing" | "model_load_failed" => OcrError::ModelMissing { message },
        _ => OcrError::Refused { code, message },
    }
}

/// A running Python OCR worker. Killing or dropping it terminates the child;
/// a cancelled/timed-out request always kills the child so a late answer can
/// never be consumed and a GPU context cannot leak.
enum ReadEvent {
    Line(String),
    /// The bounded line reader stopped before allocating more than
    /// max_response_bytes; the caller rejects and kills the worker.
    TooLong { bytes: usize },
}

struct WriteJob {
    bytes: Vec<u8>,
    done: Sender<std::io::Result<()>>,
}

pub struct OcrWorker {
    child: Child,
    writer: Option<Sender<WriteJob>>,
    writer_thread: Option<JoinHandle<()>>,
    rx: Receiver<ReadEvent>,
    reader: Option<JoinHandle<()>>,
    stderr_tail: Arc<Mutex<Vec<String>>>,
    stderr_thread: Option<JoinHandle<()>>,
    ready: Value,
    config: OcrConfig,
    alive: bool,
}

impl OcrWorker {
    /// Start the worker and wait for its ready line. cancel is polled while
    /// waiting. Startup refusals are returned as typed errors and the child is
    /// reaped before returning.
    pub fn spawn(config: OcrConfig, cancel: Option<&dyn Fn() -> bool>) -> Result<Self, OcrError> {
        if config.vram_budget_mib == 0 {
            return Err(OcrError::InvalidRequest("vram_budget_mib must be positive".to_owned()));
        }
        let mut command = Command::new(&config.python);
        command
            .arg(&config.worker_script)
            .arg("--vram-budget-mib")
            .arg(config.vram_budget_mib.to_string())
            .arg("--max-frame-bytes")
            .arg(config.max_frame_bytes.to_string());
        if let Some(dir) = &config.model_dir {
            command.arg("--model-dir").arg(dir);
        }
        // Never hand the Host environment to a Python child. env_clear drops
        // every API key/token/proxy and Python import hook (PYTHONPATH,
        // PYTHONSTARTUP, PYTHONHOME, ...); only runtime essentials and GPU
        // selection knobs are copied, then the two UTF-8 settings are set.
        command.env_clear();
        for (key, value) in child_environment_pairs(std::env::vars_os()) {
            command.env(key, value);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        for arg in &config.extra_args {
            command.arg(arg);
        }
        let mut child = command
            .spawn()
            .map_err(|error| OcrError::SpawnFailed(format!("cannot start local OCR worker: {error}")))?;
        let Some(stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(OcrError::SpawnFailed("worker stdin was not piped".to_owned()));
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(OcrError::SpawnFailed("worker stdout was not piped".to_owned()));
        };
        let Some(stderr) = child.stderr.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(OcrError::SpawnFailed("worker stderr was not piped".to_owned()));
        };
        // A dedicated writer thread means recognize() can poll cancellation
        // and the request deadline even if a stalled worker never reads
        // stdin and the pipe fills. Killing the child unblocks the pipe write.
        let (write_tx, write_rx) = mpsc::channel::<WriteJob>();
        let writer_thread = std::thread::spawn(move || {
            let mut stdin = stdin;
            for job in write_rx {
                let result = stdin.write_all(&job.bytes).and_then(|()| stdin.flush());
                let failed = result.is_err();
                let _ = job.done.send(result);
                if failed {
                    break;
                }
            }
        });
        let max_response_bytes = config.max_response_bytes.max(1);
        let (tx, rx) = mpsc::channel::<ReadEvent>();
        let reader = std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                // Bounded line read: fill_buf gives borrowed bytes only, and
                // we never grow the line past max_response_bytes. An oversized
                // unterminated line is reported immediately instead of being
                // accumulated until the response timeout.
                let mut line: Vec<u8> = Vec::new();
                loop {
                    let available = match reader.fill_buf() {
                        Ok(bytes) => bytes,
                        Err(_) => return,
                    };
                    if available.is_empty() {
                        if !line.is_empty() {
                            let text = String::from_utf8_lossy(&line);
                            let trimmed = text.trim_end_matches(['\r', '\n']);
                            if !trimmed.is_empty() {
                                let _ = tx.send(ReadEvent::Line(trimmed.to_owned()));
                            }
                        }
                        return;
                    }
                    let newline = available.iter().position(|&byte| byte == b'\n');
                    let chunk = newline.unwrap_or(available.len());
                    if line.len().saturating_add(chunk) > max_response_bytes {
                        let _ = tx.send(ReadEvent::TooLong { bytes: line.len().saturating_add(chunk) });
                        return;
                    }
                    line.extend_from_slice(&available[..chunk]);
                    reader.consume(chunk + usize::from(newline.is_some()));
                    if newline.is_some() {
                        let text = String::from_utf8_lossy(&line);
                        let trimmed = text.trim_end_matches('\r');
                        if !trimmed.is_empty() && tx.send(ReadEvent::Line(trimmed.to_owned())).is_err() {
                            return;
                        }
                        break;
                    }
                }
            }
        });
        let stderr_tail = Arc::new(Mutex::new(Vec::<String>::new()));
        let tail_sink = stderr_tail.clone();
        let stderr_thread = std::thread::spawn(move || {
            // Diagnostics only: bound the whole stderr stream to 64 KiB so a
            // noisy or hostile child cannot grow memory with an unterminated line.
            let mut reader = BufReader::new(stderr).take(64 * 1024);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let bounded: String = trimmed.chars().take(240).collect();
                        let mut tail = tail_sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                        if tail.len() >= STDERR_TAIL_LINES {
                            tail.remove(0);
                        }
                        tail.push(bounded);
                    }
                }
            }
        });
        let mut worker = Self {
            child,
            writer: Some(write_tx),
            writer_thread: Some(writer_thread),
            rx,
            reader: Some(reader),
            stderr_tail,
            stderr_thread: Some(stderr_thread),
            ready: Value::Null,
            config,
            alive: true,
        };
        match worker.handshake(cancel) {
            Ok(()) => Ok(worker),
            Err(error) => {
                worker.abort();
                Err(error)
            }
        }
    }

    /// Parsed ready line from the worker (engine, device, models, VRAM).
    pub fn ready(&self) -> &Value {
        &self.ready
    }

    pub fn config(&self) -> &OcrConfig {
        &self.config
    }

    fn handshake(&mut self, cancel: Option<&dyn Fn() -> bool>) -> Result<(), OcrError> {
        let deadline = Instant::now() + Duration::from_millis(self.config.startup_timeout_ms);
        let timeout_ms = self.config.startup_timeout_ms;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(OcrError::Timeout {
                    phase: "startup",
                    timeout_ms: self.config.startup_timeout_ms,
                });
            }
            let line = self.recv_line(deadline, timeout_ms, "startup", cancel)?;
            let value: Value = serde_json::from_str(&line)
                .map_err(|error| OcrError::InvalidResponse(format!("startup line is not JSON: {error}")))?;
            match value["type"].as_str() {
                Some("ready") => {
                    let protocol = value["protocol"].as_u64().unwrap_or(0);
                    if protocol != u64::from(OCR_PROTOCOL) {
                        return Err(OcrError::InvalidResponse(format!(
                            "worker protocol {protocol} is not {OCR_PROTOCOL}"
                        )));
                    }
                    let device = value["device"].as_str().unwrap_or("");
                    if !is_cuda_device(device) {
                        // A real worker that landed on CPU never gets past its
                        // own check; this is the bridge-side belt and braces.
                        return Err(OcrError::CpuRefused {
                            message: format!("worker reported device {device:?} instead of a CUDA device"),
                        });
                    }
                    let engine = value["engine"].as_str().unwrap_or("");
                    if engine != "easyocr" {
                        return Err(OcrError::InvalidResponse(format!(
                            "worker engine {engine:?} is not the allowed local OCR engine (easyocr)"
                        )));
                    }
                    let network = value["network"].as_str().unwrap_or("");
                    if network != "offline_downloads_disabled" {
                        return Err(OcrError::InvalidResponse(format!(
                            "worker network policy {network:?} is not offline_downloads_disabled"
                        )));
                    }
                    let budget = value["vram"]["budget_mib"].as_u64().ok_or_else(|| {
                        OcrError::InvalidResponse("ready line has no numeric vram.budget_mib".to_owned())
                    })?;
                    if budget != self.config.vram_budget_mib {
                        return Err(OcrError::InvalidResponse(format!(
                            "worker vram.budget_mib {budget} does not match configured budget {}",
                            self.config.vram_budget_mib
                        )));
                    }
                    self.ready = value;
                    return Ok(());
                }
                Some("error") => return Err(map_worker_error(&value, &self.config)),
                other => {
                    return Err(OcrError::InvalidResponse(format!(
                        "unexpected startup message type {other:?}"
                    )));
                }
            }
        }
    }

    fn recv_line(
        &mut self,
        deadline: Instant,
        timeout_ms: u64,
        phase: &'static str,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> Result<String, OcrError> {
        loop {
            if cancel.is_some_and(|probe| probe()) {
                return Err(OcrError::Cancelled);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(OcrError::Timeout {
                    phase,
                    timeout_ms,
                });
            }
            let slice = (deadline - now).min(Duration::from_millis(20));
            match self.rx.recv_timeout(slice) {
                Ok(ReadEvent::Line(line)) => return Ok(line),
                Ok(ReadEvent::TooLong { bytes }) => {
                    return Err(OcrError::InvalidResponse(format!(
                        "worker response of at least {bytes} bytes exceeds max_response_bytes {}",
                        self.config.max_response_bytes
                    )));
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    // The reader thread only ends at EOF; give a just-exited
                    // child a short moment to expose its exit status.
                    let mut code = None;
                    for _ in 0..20 {
                        match self.child.try_wait() {
                            Ok(Some(status)) => {
                                code = status.code();
                                break;
                            }
                            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                            Err(_) => break,
                        }
                    }
                    // Let the stderr reader drain the final lines of a worker
                    // that wrote a diagnostic just before exiting.
                    for _ in 0..20 {
                        if !self.stderr_tail.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).is_empty() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    return Err(OcrError::WorkerExited { code, stderr_tail: self.stderr_tail_string() });
                }
            }
        }
    }

    fn stderr_tail_string(&self) -> String {
        self.stderr_tail
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .join(" | ")
    }

    /// Kill and reap the child immediately. Idempotent.
    fn abort(&mut self) {
        self.alive = false;
        // Dropping the sender ends the writer thread once its current pipe
        // write fails; killing the child closes the read end of that pipe.
        self.writer.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn validate_request(&self, request: &OcrRequest) -> Result<(), OcrError> {
        let id = request.request_id;
        if id.is_empty()
            || id.len() > 64
            || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
        {
            return Err(OcrError::InvalidRequest(
                "request_id must be 1..=64 ASCII letters, digits or -_.:".to_owned(),
            ));
        }
        if request.expires_at_ms == 0 {
            return Err(OcrError::InvalidRequest("expires_at_ms must be positive".to_owned()));
        }
        let frame = request.frame;
        if frame.width == 0 || frame.height == 0 || frame.width > MAX_DIM || frame.height > MAX_DIM {
            return Err(OcrError::InvalidRequest(format!(
                "frame dimensions {}x{} are outside 1..={MAX_DIM}",
                frame.width, frame.height
            )));
        }
        let expected = (frame.width as usize)
            .checked_mul(frame.height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| OcrError::InvalidRequest("frame dimensions overflow".to_owned()))?;
        if frame.rgba.len() != expected {
            return Err(OcrError::InvalidRequest(format!(
                "rgba8 length {} does not match {}x{}x4={expected}",
                frame.rgba.len(),
                frame.width,
                frame.height
            )));
        }
        if expected > self.config.max_frame_bytes {
            return Err(OcrError::InvalidRequest(format!(
                "frame of {expected} bytes exceeds max_frame_bytes {}",
                self.config.max_frame_bytes
            )));
        }
        Ok(())
    }

    /// Send one frame and wait for its validated result. No automatic retry
    /// happens here, on any path. cancel is polled while waiting; if it turns
    /// true the worker is killed immediately and Cancelled is returned.
    pub fn recognize(
        &mut self,
        request: &OcrRequest<'_>,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> Result<OcrOutcome, OcrError> {
        if !self.alive {
            return Err(OcrError::WorkerExited { code: None, stderr_tail: "worker is not running".to_owned() });
        }
        self.validate_request(request)?;
        if cancel.is_some_and(|probe| probe()) {
            self.abort();
            return Err(OcrError::Cancelled);
        }
        let now = wall_clock_ms();
        if now >= request.expires_at_ms {
            // Refuse before doing any GPU work or even base64 encoding.
            return Ok(OcrOutcome::Expired {
                request_id: request.request_id.to_owned(),
                generation: request.generation,
                expires_at_ms: request.expires_at_ms,
                reason: "expired_before_dispatch".to_owned(),
                observed_at_ms: Some(now),
            });
        }
        let frame = request.frame;
        let payload = json!({
            "type": "recognize",
            "request_id": request.request_id,
            "generation": request.generation,
            "expires_at_ms": request.expires_at_ms,
            "image": {
                "format": "rgba8",
                "width": frame.width,
                "height": frame.height,
                "data": base64_encode(frame.rgba),
            }
        });
        let mut line = serde_json::to_string(&payload)
            .map_err(|error| OcrError::InvalidRequest(format!("cannot encode request: {error}")))?;
        line.push('\n');
        // One request deadline covers both writing the (possibly 32 MiB)
        // request line through a dedicated writer thread and waiting for the
        // response. Cancellation is polled during both phases.
        let deadline = Instant::now() + Duration::from_millis(self.config.request_timeout_ms);
        let attempt = (|| -> Result<OcrOutcome, OcrError> {
            self.write_request(line.into_bytes(), deadline, cancel)?;
            self.wait_for_response(request, deadline, cancel)
        })();
        match attempt {
            Ok(outcome) => Ok(outcome),
            Err(error) => {
                // A cancelled/timed-out request must not leave a late answer
                // queued or a GPU context alive. Any protocol failure also
                // poisons this worker instance.
                self.abort();
                Err(error)
            }
        }
    }

    /// Hand the encoded request line to the writer thread and wait, polling
    /// cancel and the shared request deadline, until it is fully written.
    /// A worker that stops reading stdin cannot block the Host indefinitely.
    fn write_request(
        &mut self,
        bytes: Vec<u8>,
        deadline: Instant,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> Result<(), OcrError> {
        let Some(writer) = self.writer.as_ref() else {
            return Err(OcrError::WorkerExited { code: None, stderr_tail: "worker stdin is closed".to_owned() });
        };
        let (done_tx, done_rx) = mpsc::channel::<std::io::Result<()>>();
        if writer.send(WriteJob { bytes, done: done_tx }).is_err() {
            return Err(OcrError::WorkerExited { code: None, stderr_tail: "worker writer thread is not running".to_owned() });
        }
        loop {
            if cancel.is_some_and(|probe| probe()) {
                return Err(OcrError::Cancelled);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(OcrError::Timeout { phase: "request_write", timeout_ms: self.config.request_timeout_ms });
            }
            let slice = (deadline - now).min(Duration::from_millis(20));
            match done_rx.recv_timeout(slice) {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(error)) => {
                    return Err(OcrError::WorkerExited {
                        code: None,
                        stderr_tail: format!("write failed: {error}; {}", self.stderr_tail_string()),
                    });
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(OcrError::WorkerExited {
                        code: None,
                        stderr_tail: format!("worker writer thread ended; {}", self.stderr_tail_string()),
                    });
                }
            }
        }
    }

    fn wait_for_response(
        &mut self,
        request: &OcrRequest<'_>,
        deadline: Instant,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> Result<OcrOutcome, OcrError> {
        let timeout_ms = self.config.request_timeout_ms;
        let line = self.recv_line(deadline, timeout_ms, "recognize", cancel)?;
        let value: Value = serde_json::from_str(&line)
            .map_err(|error| OcrError::InvalidResponse(format!("result line is not JSON: {error}")))?;
        match value["type"].as_str() {
            Some("result") => parse_result(&value, request, &self.config),
            Some("error") => Err(map_worker_error(&value, &self.config)),
            other => Err(OcrError::InvalidResponse(format!(
                "unexpected worker message type {other:?}"
            ))),
        }
    }
}

impl Drop for OcrWorker {
    fn drop(&mut self) {
        if self.alive {
            self.alive = false;
            let mut sent = false;
            if let Some(writer) = self.writer.take() {
                let (done_tx, done_rx) = mpsc::channel::<std::io::Result<()>>();
                if writer.send(WriteJob { bytes: b"{\"type\":\"shutdown\"}\n".to_vec(), done: done_tx }).is_ok() {
                    sent = matches!(done_rx.recv_timeout(Duration::from_millis(200)), Ok(Ok(())));
                }
                drop(writer);
            }
            if sent {
                let deadline = Instant::now() + Duration::from_millis(200);
                loop {
                    match self.child.try_wait() {
                        Ok(Some(_)) => break,
                        _ if Instant::now() >= deadline => break,
                        _ => std::thread::sleep(Duration::from_millis(5)),
                    }
                }
            }
            // Whether graceful exit worked or not, make sure no child remains.
            if matches!(self.child.try_wait(), Ok(None) | Err(_)) {
                let _ = self.child.kill();
            }
            let _ = self.child.wait();
        } else {
            self.writer.take();
        }
        if let Some(writer) = self.writer_thread.take() {
            // The child is already reaped or asked to exit, so a blocked pipe
            // write now fails and this join is bounded by the pipe teardown.
            let _ = writer.join();
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        if let Some(stderr) = self.stderr_thread.take() {
            let _ = stderr.join();
        }
    }
}

fn as_u64(value: &Value, field: &str) -> Result<u64, OcrError> {
    value
        .as_u64()
        .ok_or_else(|| OcrError::InvalidResponse(format!("worker field {field} is not an unsigned integer")))
}

fn as_f64(value: &Value, field: &str) -> Result<f64, OcrError> {
    let number = value
        .as_f64()
        .ok_or_else(|| OcrError::InvalidResponse(format!("worker field {field} is not a number")))?;
    if !number.is_finite() {
        return Err(OcrError::InvalidResponse(format!("worker field {field} is not finite")));
    }
    Ok(number)
}

fn parse_result(value: &Value, request: &OcrRequest<'_>, config: &OcrConfig) -> Result<OcrOutcome, OcrError> {
    let bad = |why: &str| OcrError::InvalidResponse(format!("worker result: {why}"));
    let echoed_id = value["request_id"].as_str().ok_or_else(|| bad("missing request_id"))?;
    let echoed_generation = as_u64(&value["generation"], "generation")?;
    let echoed_expiry = as_u64(&value["expires_at_ms"], "expires_at_ms")?;
    if echoed_id != request.request_id || echoed_generation != request.generation || echoed_expiry != request.expires_at_ms {
        return Err(bad("request_id/generation/expires_at_ms do not match the request"));
    }
    match value["status"].as_str() {
        Some("expired") => {
            let reason = value["reason"].as_str().unwrap_or("expired").to_owned();
            let observed = value["observed_at_ms"].as_u64();
            Ok(OcrOutcome::Expired {
                request_id: request.request_id.to_owned(),
                generation: request.generation,
                expires_at_ms: request.expires_at_ms,
                reason,
                observed_at_ms: observed,
            })
        }
        Some("refused") => {
            let code = value["code"].as_str().filter(|s| !s.is_empty()).ok_or_else(|| bad("refused status has no code"))?;
            let message = value["message"].as_str().unwrap_or("worker refused the request").to_owned();
            Ok(OcrOutcome::Refused {
                request_id: request.request_id.to_owned(),
                generation: request.generation,
                expires_at_ms: request.expires_at_ms,
                code: code.to_owned(),
                message,
            })
        }
        Some("ok") => {
            let width = u32::try_from(as_u64(&value["width"], "width")?).map_err(|_| bad("width out of range"))?;
            let height = u32::try_from(as_u64(&value["height"], "height")?).map_err(|_| bad("height out of range"))?;
            if width != request.frame.width || height != request.frame.height {
                return Err(bad("width/height do not match the request"));
            }
            let completed_at_ms = as_u64(&value["completed_at_ms"], "completed_at_ms")?;
            let latency_ms = as_f64(&value["latency_ms"], "latency_ms")?;
            if latency_ms < 0.0 {
                return Err(bad("latency_ms is negative"));
            }
            let memory_value = &value["memory"];
            let memory = OcrMemory {
                budget_mib: as_u64(&memory_value["budget_mib"], "memory.budget_mib")?,
                peak_allocated_mib: as_f64(&memory_value["peak_allocated_mib"], "memory.peak_allocated_mib")?,
                allocated_mib: as_f64(&memory_value["allocated_mib"], "memory.allocated_mib")?,
                reserved_mib: as_f64(&memory_value["reserved_mib"], "memory.reserved_mib")?,
                free_mib: as_f64(&memory_value["free_mib"], "memory.free_mib")?,
            };
            if memory.budget_mib != config.vram_budget_mib {
                return Err(bad("memory.budget_mib does not match the configured budget"));
            }
            let tolerance = 0.05;
            if memory.peak_allocated_mib > memory.budget_mib as f64 + tolerance
                || memory.reserved_mib > memory.budget_mib as f64 + tolerance
            {
                return Err(bad("worker reported memory above the declared VRAM budget"));
            }
            let raw_regions = value["regions"].as_array().ok_or_else(|| bad("regions is not an array"))?;
            if raw_regions.len() > MAX_REGIONS {
                return Err(bad("region count exceeds the bridge limit"));
            }
            let mut regions = Vec::with_capacity(raw_regions.len());
            for region in raw_regions {
                let text = region["text"].as_str().ok_or_else(|| bad("region text is not a string"))?;
                if text.chars().count() > MAX_TEXT_CHARS {
                    return Err(bad("region text exceeds the bridge limit"));
                }
                let bbox = region["bbox"].as_array().ok_or_else(|| bad("region bbox is not an array"))?;
                if bbox.len() != 4 {
                    return Err(bad("region bbox must have four points"));
                }
                let mut points = Vec::with_capacity(4);
                for point in bbox {
                    let pair = point.as_array().ok_or_else(|| bad("bbox point is not an array"))?;
                    if pair.len() != 2 {
                        return Err(bad("bbox point must be [x, y]"));
                    }
                    let x = as_f64(&pair[0], "bbox.x")?;
                    let y = as_f64(&pair[1], "bbox.y")?;
                    points.push([x, y]);
                }
                let confidence = as_f64(&region["confidence"], "region.confidence")?;
                if !(0.0..=1.0).contains(&confidence) {
                    return Err(bad("region confidence is outside [0, 1]"));
                }
                regions.push(OcrRegion { text: text.to_owned(), bbox: points, confidence });
            }
            let now = wall_clock_ms();
            if completed_at_ms >= request.expires_at_ms || now >= request.expires_at_ms {
                return Ok(OcrOutcome::Expired {
                    request_id: request.request_id.to_owned(),
                    generation: request.generation,
                    expires_at_ms: request.expires_at_ms,
                    reason: if completed_at_ms >= request.expires_at_ms {
                        "expired_after_inference".to_owned()
                    } else {
                        "expired_on_delivery".to_owned()
                    },
                    observed_at_ms: Some(now),
                });
            }
            Ok(OcrOutcome::Recognized(OcrResult {
                request_id: request.request_id.to_owned(),
                generation: request.generation,
                expires_at_ms: request.expires_at_ms,
                width,
                height,
                regions,
                latency_ms,
                completed_at_ms,
                memory,
            }))
        }
        other => Err(bad(&format!("unknown status {other:?}"))),
    }
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let a = chunk[0];
        let b = if chunk.len() > 1 { chunk[1] } else { 0 };
        let c = if chunk.len() > 2 { chunk[2] } else { 0 };
        out.push(TABLE[(a >> 2) as usize] as char);
        out.push(TABLE[(((a & 0x03) << 4) | (b >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b & 0x0f) << 2) | (c >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(c & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        let sample: Vec<u8> = (0u16..=255).map(|v| v as u8).collect();
        assert_eq!(base64_encode(&sample), "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIjJCUmJygpKissLS4vMDEyMzQ1Njc4OTo7PD0+P0BBQkNERUZHSElKS0xNTk9QUVJTVFVWV1hZWltcXV5fYGFiY2RlZmdoaWprbG1ub3BxcnN0dXZ3eHl6e3x9fn+AgYKDhIWGh4iJiouMjY6PkJGSk5SVlpeYmZqbnJ2en6ChoqOkpaanqKmqq6ytrq+wsbKztLW2t7i5uru8vb6/wMHCw8TFxsfIycrLzM3Oz9DR0tPU1dbX2Nna29zd3t/g4eLj5OXm5+jp6uvs7e7v8PHy8/T19vf4+fr7/P3+/w==");
    }

    #[test]
    fn wall_clock_is_plausible_epoch_ms() {
        assert!(wall_clock_ms() > 1_700_000_000_000);
    }

    #[test]
    fn child_environment_drops_secrets_and_python_import_hooks() {
        let parent: Vec<(OsString, OsString)> = [
            ("PATH", "C:\\runtime"),
            ("SYSTEMROOT", "C:\\Windows"),
            ("CUDA_VISIBLE_DEVICES", "0"),
            ("CUDA_PATH_V12_6", "C:\\CUDA"),
            ("TORCH_HOME", "D:\\torch-cache"),
            ("DEEPSEEK_API_KEY", "sk-secret"),
            ("OPENAI_API_KEY", "sk-secret"),
            ("HF_TOKEN", "hf-secret"),
            ("HTTP_PROXY", "http://user:pass@proxy"),
            ("PYTHONPATH", "C:\\attacker"),
            ("PYTHONSTARTUP", "C:\\attacker.py"),
            ("PYTHONHOME", "C:\\other-python"),
            ("PYTHONUSERBASE", "C:\\other-site"),
            ("PYTHONIOENCODING", "evil-encoding"),
            ("PYTHONUTF8", "0"),
            ("CARGO_MANIFEST_DIR", "C:\\repo"),
            ("RUSTUP_HOME", "C:\\rust"),
        ]
        .into_iter()
        .map(|(key, value)| (OsString::from(key), OsString::from(value)))
        .collect();
        let child = child_environment_pairs(parent);
        let get = |name: &str| child.iter().filter(|(key, _)| key == name).map(|(_, value)| value.to_str().unwrap()).collect::<Vec<_>>();
        assert_eq!(get("PATH"), vec!["C:\\runtime"]);
        assert_eq!(get("SYSTEMROOT"), vec!["C:\\Windows"]);
        assert_eq!(get("CUDA_VISIBLE_DEVICES"), vec!["0"]);
        assert_eq!(get("CUDA_PATH_V12_6"), vec!["C:\\CUDA"]);
        assert_eq!(get("TORCH_HOME"), vec!["D:\\torch-cache"]);
        assert_eq!(get("PYTHONIOENCODING"), vec!["utf-8"], "bridge setting wins");
        assert_eq!(get("PYTHONUTF8"), vec!["1"], "bridge setting wins");
        for secret in [
            "DEEPSEEK_API_KEY", "OPENAI_API_KEY", "HF_TOKEN", "HTTP_PROXY", "PYTHONPATH",
            "PYTHONSTARTUP", "PYTHONHOME", "PYTHONUSERBASE", "CARGO_MANIFEST_DIR", "RUSTUP_HOME",
        ] {
            assert!(get(secret).is_empty(), "{secret} must not reach the worker child");
        }
    }

    #[test]
    fn cuda_device_requires_cuda_or_numeric_index() {
        assert!(is_cuda_device("cuda"));
        assert!(is_cuda_device("cuda:0"));
        assert!(is_cuda_device("cuda:12"));
        assert!(!is_cuda_device("cudafake:0"));
        assert!(!is_cuda_device("cuda:"));
        assert!(!is_cuda_device("cuda:abc"));
        assert!(!is_cuda_device("cpu"));
        assert!(!is_cuda_device(""));
    }
}
