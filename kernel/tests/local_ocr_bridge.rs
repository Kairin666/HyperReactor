//! Deterministic boundary tests for the independent local OCR bridge.
//!
//! These use tools/local_ocr/fake_ocr_worker.py (same JSONL protocol, no torch
//! or GPU) and cover strict ready/result validation, bounded response-line
//! reads, worker crash diagnostics, timeout/cancel for a blocked stdin write,
//! and timeout/cancel while waiting for a hanging worker's response. Host and
//! Trigger semantics live in local_ocr_operator.rs (which also holds the
//! ignored real-GPU tests). Child-environment scrubbing lives in the separate
//! single-test local_ocr_env target, so this binary contains no process-wide
//! env mutation and is safe to run with Cargo's default parallel test threads.

use hyperreactor_kernel::local_ocr::{
    OcrConfig, OcrError, OcrFrame, OcrOutcome, OcrRequest, OcrWorker, wall_clock_ms,
};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

fn repo_path(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(relative)
}
fn fake_worker() -> PathBuf {
    repo_path("tools/local_ocr/fake_ocr_worker.py")
}
fn python_program() -> std::ffi::OsString {
    std::env::var_os("HR_LOCAL_OCR_PYTHON").unwrap_or_else(|| "python".into())
}
fn fake_config(mode: &str, delay_ms: u64) -> OcrConfig {
    OcrConfig::new(fake_worker())
        .python_program(python_program())
        .with_vram_budget_mib(1024)
        .with_timeouts_ms(10_000, 15_000)
        .with_extra_args([
            "--mode".to_owned(),
            mode.to_owned(),
            "--delay-ms".to_owned(),
            delay_ms.to_string(),
            "--refuse-code".to_owned(),
            "cuda_oom".to_owned(),
        ])
}
fn fake_extra(mut config: OcrConfig, args: &[&str]) -> OcrConfig {
    config
        .extra_args
        .extend(args.iter().map(|arg| (*arg).to_owned()));
    config
}
fn small_frame_pixels() -> Vec<u8> {
    vec![3u8; 64 * 48 * 4]
}

fn unique_temp_path(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("{tag}-{}-{nanos}.jsonl", std::process::id()))
}

/// Read the fake worker's append-only lifecycle log. Each child writes one
/// `ready` event before announcing ready, then one `request` event for every
/// fully validated recognize line it reads.
fn lifecycle_events(path: &Path) -> Vec<Value> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|error| panic!("lifecycle line {line:?}: {error}"))
        })
        .collect()
}

/// Assert that exactly one process announced ready, that it handled exactly
/// the listed requests, and that no event came from a different process.
fn assert_one_ready_and_requests(events: &[Value], request_ids: &[&str]) -> u64 {
    let ready: Vec<&Value> = events
        .iter()
        .filter(|event| event["event"] == "ready")
        .collect();
    assert_eq!(
        ready.len(),
        1,
        "exactly one worker process start/load (events: {events:?})"
    );
    let pid = ready[0]["pid"]
        .as_u64()
        .expect("ready event carries the worker pid");
    let observed: Vec<&str> = events
        .iter()
        .filter(|event| event["event"] == "request")
        .map(|event| {
            event["request_id"]
                .as_str()
                .expect("request event carries request_id")
        })
        .collect();
    assert_eq!(
        observed, request_ids,
        "only fully validated requests reached the worker (events: {events:?})"
    );
    for event in events {
        assert_eq!(
            event["pid"].as_u64(),
            Some(pid),
            "every event comes from the same process: {events:?}"
        );
    }
    assert_eq!(
        events.len(),
        1 + request_ids.len(),
        "unexpected lifecycle event (events: {events:?})"
    );
    pid
}

fn assert_recognized(
    outcome: Result<OcrOutcome, OcrError>,
    request_id: &str,
    generation: u64,
    width: u32,
    height: u32,
) {
    match outcome {
        Ok(OcrOutcome::Recognized(result)) => {
            assert_eq!(result.request_id, request_id);
            assert_eq!(result.generation, generation);
            assert_eq!((result.width, result.height), (width, height));
            assert_eq!(
                result.regions.len(),
                2,
                "fake result has two regions: {result:?}"
            );
            assert_eq!(result.regions[0].text, format!("frame {width}x{height}"));
            assert_eq!(result.regions[1].text, "保存更改");
            assert_eq!(result.memory.budget_mib, 1024);
            assert!(
                result.completed_at_ms < result.expires_at_ms,
                "result is still in time"
            );
        }
        other => panic!("expected a Recognized outcome for {request_id}, got {other:?}"),
    }
}

#[test]
fn bridge_rejects_inconsistent_or_non_cuda_ready_lines_and_reaps_the_child() {
    for (kind, expected_code) in [
        ("budget", "invalid_worker_response"),
        ("engine", "invalid_worker_response"),
        ("device", "cpu_fallback_refused"),
        ("network", "invalid_worker_response"),
        ("protocol", "invalid_worker_response"),
        ("missing-vram", "invalid_worker_response"),
    ] {
        let config = fake_extra(fake_config("ok", 0), &["--bad-ready", kind]);
        let error = match OcrWorker::spawn(config, None) {
            Ok(_) => panic!("bad ready line {kind} must be rejected"),
            Err(error) => error,
        };
        assert_eq!(error.code(), expected_code, "bad-ready {kind}: {error:?}");
        assert!(!error.message().is_empty());
    }
}

#[test]
fn bridge_rejects_malformed_or_inconsistent_results_and_poisons_the_worker() {
    let pixels = small_frame_pixels();
    for anomaly in [
        "invalid_json",
        "unknown_status",
        "wrong_generation",
        "wrong_request_id",
        "wrong_expires",
        "bad_confidence",
        "bad_bbox",
        "over_budget_memory",
        "reserved_over_budget",
        "nan_confidence",
        "text_too_long",
        "too_many_regions",
    ] {
        let config = fake_extra(fake_config("ok", 0), &["--anomaly", anomaly]);
        let mut worker = match OcrWorker::spawn(config, None) {
            Ok(worker) => worker,
            Err(error) => panic!("fake worker for anomaly {anomaly} did not start: {error:?}"),
        };
        let request = OcrRequest {
            request_id: "bad-result",
            generation: 77,
            expires_at_ms: wall_clock_ms() + 60_000,
            frame: OcrFrame {
                width: 64,
                height: 48,
                rgba: &pixels,
            },
        };
        let error = match worker.recognize(&request, None) {
            Ok(outcome) => panic!("anomaly {anomaly} must not be accepted: {outcome:?}"),
            Err(error) => error,
        };
        assert_eq!(
            error.code(),
            "invalid_worker_response",
            "anomaly {anomaly}: {error:?}"
        );
        let again = match worker.recognize(&request, None) {
            Ok(outcome) => panic!("poisoned worker accepted a request: {outcome:?}"),
            Err(error) => error,
        };
        assert_eq!(
            again.code(),
            "worker_exited",
            "anomaly {anomaly}: bridge must kill the bad worker"
        );
    }
}

#[test]
fn bridge_reports_nonzero_worker_exit_and_bounded_stderr_tail() {
    let config = fake_extra(fake_config("ok", 0), &["--anomaly", "crash"]);
    let mut worker = match OcrWorker::spawn(config, None) {
        Ok(worker) => worker,
        Err(error) => panic!("fake crash worker did not start: {error:?}"),
    };
    let pixels = small_frame_pixels();
    let request = OcrRequest {
        request_id: "crash-check",
        generation: 5,
        expires_at_ms: wall_clock_ms() + 60_000,
        frame: OcrFrame {
            width: 64,
            height: 48,
            rgba: &pixels,
        },
    };
    let error = match worker.recognize(&request, None) {
        Ok(outcome) => panic!("crashing worker must not yield an outcome: {outcome:?}"),
        Err(error) => error,
    };
    match &error {
        OcrError::WorkerExited { code, stderr_tail } => {
            assert_eq!(
                *code,
                Some(7),
                "exit status from the mid-request crash: {error:?}"
            );
            assert!(
                stderr_tail.contains("fake-stderr-marker"),
                "stderr diagnostic was captured: {stderr_tail:?}"
            );
            assert!(
                stderr_tail.len() < 1_000,
                "stderr tail is bounded: {stderr_tail:?}"
            );
        }
        other => panic!("expected WorkerExited, got {other:?}"),
    }
    assert_eq!(error.code(), "worker_exited");
    let again = match worker.recognize(&request, None) {
        Ok(outcome) => panic!("exited worker accepted a request: {outcome:?}"),
        Err(error) => error,
    };
    assert_eq!(again.code(), "worker_exited");
}

#[test]
fn bridge_reuses_one_worker_for_consecutive_recognitions_and_keeps_poison_semantics() {
    // The fake worker is one child process. Its lifecycle log proves whether a
    // second ready/load or request happened, and its response echoes the
    // width/height of the request being served. Consecutive calls on one
    // OcrWorker must be served by the same process without reload.
    let pixels_small = small_frame_pixels();
    let pixels_wide = vec![5u8; 80 * 40 * 4];

    // Two successes, then a cancellation. A cancelled worker is poisoned and
    // must not be respawned or automatically retried by the next call.
    let cancel_log = unique_temp_path("hr-local-ocr-warm-cancel");
    let config = fake_extra(
        fake_config("ok", 0),
        &["--lifecycle-log", cancel_log.to_str().unwrap()],
    );
    let mut worker = OcrWorker::spawn(config, None).expect("fake warm worker must start");
    assert_one_ready_and_requests(&lifecycle_events(&cancel_log), &[]);

    let first = OcrRequest {
        request_id: "warm-1",
        generation: 11,
        expires_at_ms: wall_clock_ms() + 60_000,
        frame: OcrFrame {
            width: 64,
            height: 48,
            rgba: &pixels_small,
        },
    };
    assert_recognized(worker.recognize(&first, None), "warm-1", 11, 64, 48);
    let pid = assert_one_ready_and_requests(&lifecycle_events(&cancel_log), &["warm-1"]);

    let second = OcrRequest {
        request_id: "warm-2",
        generation: 12,
        expires_at_ms: wall_clock_ms() + 60_000,
        frame: OcrFrame {
            width: 80,
            height: 40,
            rgba: &pixels_wide,
        },
    };
    assert_recognized(worker.recognize(&second, None), "warm-2", 12, 80, 40);
    assert_eq!(
        assert_one_ready_and_requests(&lifecycle_events(&cancel_log), &["warm-1", "warm-2"]),
        pid,
        "both successful responses came from the same process and it never re-announced ready"
    );

    let cancelled = OcrRequest {
        request_id: "warm-cancel",
        generation: 13,
        expires_at_ms: wall_clock_ms() + 60_000,
        frame: OcrFrame {
            width: 64,
            height: 48,
            rgba: &pixels_small,
        },
    };
    let always_cancel = || true;
    let error = worker
        .recognize(&cancelled, Some(&always_cancel))
        .expect_err("a cancel before dispatch must return an error");
    assert_eq!(error.code(), "cancelled");
    assert_eq!(
        assert_one_ready_and_requests(&lifecycle_events(&cancel_log), &["warm-1", "warm-2"]),
        pid,
        "a pre-dispatch cancel neither sends a request nor reloads the worker"
    );
    let again = worker
        .recognize(&cancelled, None)
        .expect_err("a cancelled worker must stay poisoned");
    assert_eq!(again.code(), "worker_exited");
    assert_eq!(
        assert_one_ready_and_requests(&lifecycle_events(&cancel_log), &["warm-1", "warm-2"]),
        pid,
        "the call after cancellation must not spawn or reload a replacement worker"
    );
    drop(worker);
    let _ = std::fs::remove_file(&cancel_log);

    // Two successes, then a malformed third response. The protocol failure
    // poisons the same instance; no retry, respawn or reload is observable.
    let error_log = unique_temp_path("hr-local-ocr-warm-error");
    let config = fake_extra(
        fake_config("ok", 0),
        &[
            "--lifecycle-log",
            error_log.to_str().unwrap(),
            "--anomaly",
            "invalid_json",
            "--anomaly-after",
            "3",
        ],
    );
    let mut worker =
        OcrWorker::spawn(config, None).expect("fake warm worker with a late anomaly must start");
    let pid = assert_one_ready_and_requests(&lifecycle_events(&error_log), &[]);

    let first = OcrRequest {
        request_id: "reuse-1",
        generation: 21,
        expires_at_ms: wall_clock_ms() + 60_000,
        frame: OcrFrame {
            width: 64,
            height: 48,
            rgba: &pixels_small,
        },
    };
    assert_recognized(worker.recognize(&first, None), "reuse-1", 21, 64, 48);
    let second = OcrRequest {
        request_id: "reuse-2",
        generation: 22,
        expires_at_ms: wall_clock_ms() + 60_000,
        frame: OcrFrame {
            width: 80,
            height: 40,
            rgba: &pixels_wide,
        },
    };
    assert_recognized(worker.recognize(&second, None), "reuse-2", 22, 80, 40);
    assert_eq!(
        assert_one_ready_and_requests(&lifecycle_events(&error_log), &["reuse-1", "reuse-2"]),
        pid,
        "both successful responses came from the same process and it never re-announced ready"
    );

    let third = OcrRequest {
        request_id: "reuse-3",
        generation: 23,
        expires_at_ms: wall_clock_ms() + 60_000,
        frame: OcrFrame {
            width: 64,
            height: 48,
            rgba: &pixels_small,
        },
    };
    let error = worker
        .recognize(&third, None)
        .expect_err("the third, malformed response must fail");
    assert_eq!(error.code(), "invalid_worker_response");
    assert_eq!(
        assert_one_ready_and_requests(
            &lifecycle_events(&error_log),
            &["reuse-1", "reuse-2", "reuse-3"]
        ),
        pid,
        "the failing request was served once by the same process; no retry was issued"
    );
    let again = worker
        .recognize(&third, None)
        .expect_err("a malformed result must stay poisonous after warm reuse");
    assert_eq!(again.code(), "worker_exited");
    assert_eq!(
        assert_one_ready_and_requests(
            &lifecycle_events(&error_log),
            &["reuse-1", "reuse-2", "reuse-3"]
        ),
        pid,
        "the call after a malformed result must not spawn or reload a replacement worker"
    );
    drop(worker);
    let _ = std::fs::remove_file(&error_log);
}
#[test]
fn bridge_bounds_a_hanging_worker_recognize_wait_by_timeout_and_cancel() {
    // --mode hang: the fake worker emits ready, reads and validates the
    // recognize request, then sleeps 30 s without answering. The request line
    // was written completely; the timeout/cancel must bound the response wait.
    let pixels = small_frame_pixels();

    let mut timed = fake_config("hang", 0);
    timed.request_timeout_ms = 250;
    let mut worker = match OcrWorker::spawn(timed, None) {
        Ok(worker) => worker,
        Err(error) => panic!("fake hang worker did not start: {error:?}"),
    };
    let request = OcrRequest {
        request_id: "hang-timeout",
        generation: 1,
        expires_at_ms: wall_clock_ms() + 60_000,
        frame: OcrFrame {
            width: 64,
            height: 48,
            rgba: &pixels,
        },
    };
    let started = Instant::now();
    let error = match worker.recognize(&request, None) {
        Ok(outcome) => panic!("hanging worker must time out, got {outcome:?}"),
        Err(error) => error,
    };
    let elapsed = started.elapsed();
    match &error {
        OcrError::Timeout { phase, timeout_ms } => {
            assert_eq!(
                *phase, "recognize",
                "timeout must be attributed to waiting for the result: {error:?}"
            );
            assert_eq!(*timeout_ms, 250);
        }
        other => panic!("expected recognize-phase Timeout, got {other:?}"),
    }
    assert!(
        elapsed >= Duration::from_millis(200),
        "the recognize wait should consume the 250 ms request budget before timing out, returned after {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "recognize wait timeout must settle well under 2 s (the worker would sleep 30 s), took {elapsed:?}"
    );
    let again = match worker.recognize(&request, None) {
        Ok(outcome) => panic!("timed-out hanging worker accepted a request: {outcome:?}"),
        Err(error) => error,
    };
    assert_eq!(
        again.code(),
        "worker_exited",
        "a recognize timeout must reap/poison the child"
    );
    drop(worker);

    let mut cancellable = fake_config("hang", 0);
    cancellable.request_timeout_ms = 10_000;
    let mut worker = match OcrWorker::spawn(cancellable, None) {
        Ok(worker) => worker,
        Err(error) => panic!("fake hang worker did not start: {error:?}"),
    };
    let cancel_flag = Arc::new(AtomicUsize::new(0));
    let setter = cancel_flag.clone();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        setter.store(1, Ordering::SeqCst);
    });
    let probe = || cancel_flag.load(Ordering::SeqCst) != 0;
    let request = OcrRequest {
        request_id: "hang-cancel",
        generation: 2,
        expires_at_ms: wall_clock_ms() + 60_000,
        frame: OcrFrame {
            width: 64,
            height: 48,
            rgba: &pixels,
        },
    };
    let started = Instant::now();
    let error = match worker.recognize(&request, Some(&probe)) {
        Ok(outcome) => panic!("hanging worker must be cancellable, got {outcome:?}"),
        Err(error) => error,
    };
    let elapsed = started.elapsed();
    canceller.join().unwrap();
    assert_eq!(
        error.code(),
        "cancelled",
        "cancel must interrupt the recognize response wait: {error:?}"
    );
    assert!(
        elapsed >= Duration::from_millis(100),
        "cancel is requested at 150 ms, so recognize must not return earlier, returned after {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "recognize wait cancel must settle well under 2 s (10 s request timeout, 30 s worker hang), took {elapsed:?}"
    );
    let again = match worker.recognize(&request, None) {
        Ok(outcome) => panic!("cancelled hanging worker accepted a request: {outcome:?}"),
        Err(error) => error,
    };
    assert_eq!(
        again.code(),
        "worker_exited",
        "a recognize cancellation must reap/poison the child"
    );
}

#[test]
fn bridge_rejects_an_oversized_unterminated_response_line_while_reading() {
    let mut config = fake_extra(fake_config("ok", 0), &["--oversize-bytes", "5000"]);
    config.max_response_bytes = 1024;
    let mut worker = match OcrWorker::spawn(config, None) {
        Ok(worker) => worker,
        Err(error) => panic!("fake oversize worker did not start: {error:?}"),
    };
    let pixels = small_frame_pixels();
    let request = OcrRequest {
        request_id: "oversize-line",
        generation: 5,
        expires_at_ms: wall_clock_ms() + 60_000,
        frame: OcrFrame {
            width: 64,
            height: 48,
            rgba: &pixels,
        },
    };
    let started = Instant::now();
    let error = match worker.recognize(&request, None) {
        Ok(outcome) => panic!("oversized response must not yield an outcome: {outcome:?}"),
        Err(error) => error,
    };
    assert_eq!(error.code(), "invalid_worker_response");
    assert!(
        error.message().contains("exceeds max_response_bytes 1024"),
        "bounded reader reports the configured cap: {}",
        error.message()
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "a no-newline response over the cap must fail during reading, not wait for the request timeout, took {:?}",
        started.elapsed()
    );
    let again = match worker.recognize(&request, None) {
        Ok(outcome) => panic!("oversize-poisoned worker accepted a request: {outcome:?}"),
        Err(error) => error,
    };
    assert_eq!(again.code(), "worker_exited");
}

#[test]
fn bridge_bounds_a_stalled_worker_stdin_write_by_timeout_and_cancel() {
    // A 1024x1024 RGBA8 frame is encoded to a ~5.6 MiB request line. The fake
    // worker emits ready and then never reads stdin, so the pipe fills and the
    // writer thread blocks. Both bounds must still hold.
    let big = vec![7u8; 1024 * 1024 * 4];

    let mut timed = fake_config("no-read", 0);
    timed.request_timeout_ms = 250;
    let mut worker = match OcrWorker::spawn(timed, None) {
        Ok(worker) => worker,
        Err(error) => panic!("fake no-read worker did not start: {error:?}"),
    };
    let request = OcrRequest {
        request_id: "stall-timeout",
        generation: 1,
        expires_at_ms: wall_clock_ms() + 60_000,
        frame: OcrFrame {
            width: 1024,
            height: 1024,
            rgba: &big,
        },
    };
    let started = Instant::now();
    let error = match worker.recognize(&request, None) {
        Ok(outcome) => panic!("stalled stdin must time out, got {outcome:?}"),
        Err(error) => error,
    };
    let elapsed = started.elapsed();
    match &error {
        OcrError::Timeout { phase, timeout_ms } => {
            assert_eq!(
                *phase, "request_write",
                "timeout must be attributed to the blocked request write: {error:?}"
            );
            assert_eq!(*timeout_ms, 250);
        }
        other => panic!("expected request_write timeout, got {other:?}"),
    }
    assert!(
        elapsed < Duration::from_secs(2),
        "request timeout must bound the blocked write, took {elapsed:?}"
    );
    let again = match worker.recognize(&request, None) {
        Ok(outcome) => panic!("timed-out worker accepted a request: {outcome:?}"),
        Err(error) => error,
    };
    assert_eq!(again.code(), "worker_exited");
    drop(worker);

    let mut cancellable = fake_config("no-read", 0);
    cancellable.request_timeout_ms = 10_000;
    let mut worker = match OcrWorker::spawn(cancellable, None) {
        Ok(worker) => worker,
        Err(error) => panic!("fake no-read worker did not start: {error:?}"),
    };
    let cancel_flag = Arc::new(AtomicUsize::new(0));
    let setter = cancel_flag.clone();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        setter.store(1, Ordering::SeqCst);
    });
    let probe = || cancel_flag.load(Ordering::SeqCst) != 0;
    let request = OcrRequest {
        request_id: "stall-cancel",
        generation: 2,
        expires_at_ms: wall_clock_ms() + 60_000,
        frame: OcrFrame {
            width: 1024,
            height: 1024,
            rgba: &big,
        },
    };
    let started = Instant::now();
    let error = match worker.recognize(&request, Some(&probe)) {
        Ok(outcome) => panic!("stalled stdin must be cancellable, got {outcome:?}"),
        Err(error) => error,
    };
    let elapsed = started.elapsed();
    canceller.join().unwrap();
    assert_eq!(
        error.code(),
        "cancelled",
        "cancellation must interrupt a blocked stdin write: {error:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "cancel must interrupt the blocked write before its 10 s timeout, took {elapsed:?}"
    );
    let again = match worker.recognize(&request, None) {
        Ok(outcome) => panic!("cancelled worker accepted a request: {outcome:?}"),
        Err(error) => error,
    };
    assert_eq!(again.code(), "worker_exited");
}
