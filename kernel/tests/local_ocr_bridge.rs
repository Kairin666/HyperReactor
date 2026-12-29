//! Deterministic boundary tests for the independent local OCR bridge.
//!
//! These use tools/local_ocr/fake_ocr_worker.py (same JSONL protocol, no torch
//! or GPU) and cover environment scrubbing, strict ready/result validation,
//! bounded response-line reads, worker crash diagnostics, and timeout/cancel
//! for a blocked stdin write. Host/Trigger semantics live in
//! local_ocr_operator.rs. Real-GPU tests are the ignored ones there.

use hyperreactor_kernel::local_ocr::{
    OcrConfig, OcrError, OcrFrame, OcrRequest, OcrWorker, wall_clock_ms,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn repo_path(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(relative)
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

fn small_frame_pixels() -> Vec<u8> {
    vec![3u8; 64 * 48 * 4]
}

#[test]
fn worker_child_environment_is_scrubbed_in_the_real_subprocess() {
    let dump = unique_temp_path("hr-local-ocr-env-dump", "json");
    let _ = std::fs::remove_file(&dump);
    let canaries = [
        ("HR_LOCAL_OCR_TEST_SECRET_CANARY", "should-never-reach-the-child"),
        ("PYTHONPATH", "C:\\attacker-pythonpath"),
        ("PYTHONSTARTUP", "C:\\attacker-startup.py"),
    ];
    let previous: Vec<(&str, Option<std::ffi::OsString>)> = canaries
        .iter()
        .map(|(key, _)| (*key, std::env::var_os(key)))
        .collect();
    // SAFETY: this integration test binary is run with --test-threads=1 by the
    // documented commands. If another harness runs tests in parallel, only
    // worker children are spawned, and the bridge drops these names anyway.
    // Previous values are restored immediately after the child has started.
    unsafe {
        for (key, value) in canaries {
            std::env::set_var(key, value);
        }
    }
    let config = fake_extra(fake_config("ok", 0), &["--dump-env", dump.to_str().unwrap()]);
    let spawned = OcrWorker::spawn(config, None);
    unsafe {
        for (key, value) in &previous {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
    let worker = match spawned {
        Ok(worker) => worker,
        Err(error) => panic!("fake worker with env dump did not start: {error:?}"),
    };
    let raw = std::fs::read(&dump).expect("fake worker wrote the env-name dump before ready");
    let names: Vec<String> = serde_json::from_slice(&raw).expect("env dump is a JSON name list");
    let has = |name: &str| names.iter().any(|listed| listed.eq_ignore_ascii_case(name));
    assert!(has("PATH"), "PATH is kept for executable/DLL lookup: {names:?}");
    if cfg!(windows) {
        assert!(has("SYSTEMROOT"), "Windows SYSTEMROOT is kept: {names:?}");
        assert!(has("TEMP") && has("TMP"), "Windows temp dirs are kept: {names:?}");
    }
    assert!(has("PYTHONIOENCODING") && has("PYTHONUTF8"), "fixed UTF-8 Python settings are present");
    for forbidden in [
        "HR_LOCAL_OCR_TEST_SECRET_CANARY",
        "PYTHONPATH",
        "PYTHONSTARTUP",
        "PYTHONHOME",
        "PYTHONUSERBASE",
        "DEEPSEEK_API_KEY",
        "OPENAI_API_KEY",
        "HF_TOKEN",
        "HTTP_PROXY",
        "CARGO_MANIFEST_DIR",
    ] {
        assert!(!has(forbidden), "child environment must not contain {forbidden}: {names:?}");
    }
    drop(worker);
    let _ = std::fs::remove_file(&dump);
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
            frame: OcrFrame { width: 64, height: 48, rgba: &pixels },
        };
        let error = match worker.recognize(&request, None) {
            Ok(outcome) => panic!("anomaly {anomaly} must not be accepted: {outcome:?}"),
            Err(error) => error,
        };
        assert_eq!(error.code(), "invalid_worker_response", "anomaly {anomaly}: {error:?}");
        let again = match worker.recognize(&request, None) {
            Ok(outcome) => panic!("poisoned worker accepted a request: {outcome:?}"),
            Err(error) => error,
        };
        assert_eq!(again.code(), "worker_exited", "anomaly {anomaly}: bridge must kill the bad worker");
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
        frame: OcrFrame { width: 64, height: 48, rgba: &pixels },
    };
    let error = match worker.recognize(&request, None) {
        Ok(outcome) => panic!("crashing worker must not yield an outcome: {outcome:?}"),
        Err(error) => error,
    };
    match &error {
        OcrError::WorkerExited { code, stderr_tail } => {
            assert_eq!(*code, Some(7), "exit status from the mid-request crash: {error:?}");
            assert!(stderr_tail.contains("fake-stderr-marker"), "stderr diagnostic was captured: {stderr_tail:?}");
            assert!(stderr_tail.len() < 1_000, "stderr tail is bounded: {stderr_tail:?}");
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
        frame: OcrFrame { width: 64, height: 48, rgba: &pixels },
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
        frame: OcrFrame { width: 1024, height: 1024, rgba: &big },
    };
    let started = Instant::now();
    let error = match worker.recognize(&request, None) {
        Ok(outcome) => panic!("stalled stdin must time out, got {outcome:?}"),
        Err(error) => error,
    };
    let elapsed = started.elapsed();
    match &error {
        OcrError::Timeout { phase, timeout_ms } => {
            assert_eq!(*phase, "request_write", "timeout must be attributed to the blocked request write: {error:?}");
            assert_eq!(*timeout_ms, 250);
        }
        other => panic!("expected request_write timeout, got {other:?}"),
    }
    assert!(elapsed < Duration::from_secs(2), "request timeout must bound the blocked write, took {elapsed:?}");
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
        frame: OcrFrame { width: 1024, height: 1024, rgba: &big },
    };
    let started = Instant::now();
    let error = match worker.recognize(&request, Some(&probe)) {
        Ok(outcome) => panic!("stalled stdin must be cancellable, got {outcome:?}"),
        Err(error) => error,
    };
    let elapsed = started.elapsed();
    canceller.join().unwrap();
    assert_eq!(error.code(), "cancelled", "cancellation must interrupt a blocked stdin write: {error:?}");
    assert!(elapsed < Duration::from_secs(2), "cancel must interrupt the blocked write before its 10 s timeout, took {elapsed:?}");
    let again = match worker.recognize(&request, None) {
        Ok(outcome) => panic!("cancelled worker accepted a request: {outcome:?}"),
        Err(error) => error,
    };
    assert_eq!(again.code(), "worker_exited");
}
