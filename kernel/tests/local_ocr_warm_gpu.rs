//! Optional ignored real-GPU warm-reuse probe for the local OCR bridge.
//!
//! One OcrWorker::spawn followed by six sequential recognize calls on that same
//! worker, using only the deterministic synthetic UI fixture from
//! tools/local_ocr/make_fixture.py. No user screen is read or recorded. Raw
//! pixels stay in memory and the temporary fixture directory is deleted; the
//! optional evidence file contains only sanitized timing, memory and result
//! summary fields (no pixels, base64 or filesystem paths).
//!
//! Run:
//!   cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features \
//!     --test local_ocr_warm_gpu -- --ignored --test-threads=1 --nocapture
//!
//! To regenerate the committed summary evidence on a CUDA machine, set
//! HR_LOCAL_OCR_WARM_EVIDENCE_OUT to the desired JSON path before running.

use hyperreactor_kernel::local_ocr::{
    OcrConfig, OcrFrame, OcrOutcome, OcrRequest, OcrWorker, wall_clock_ms,
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const WARM_RUNS: u64 = 6;

fn repo_path(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(relative)
}

fn python_program() -> std::ffi::OsString {
    std::env::var_os("HR_LOCAL_OCR_PYTHON").unwrap_or_else(|| "python".into())
}

fn round3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

fn elapsed_ms(duration: Duration) -> f64 {
    round3(duration.as_secs_f64() * 1000.0)
}

fn unique_temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("{tag}-{}-{nanos}", std::process::id()))
}

/// Render the repository's deterministic synthetic UI fixture with Pillow,
/// read its RGBA8 bytes and ground truth, then delete the temporary directory.
/// The PNG/RGBA bytes are never persisted in the repository or evidence.
fn write_synthetic_fixture() -> (Vec<u8>, Value) {
    let out_dir = unique_temp_dir("hr-local-ocr-warm-fixture");
    let status = Command::new(python_program())
        .arg(repo_path("tools/local_ocr/make_fixture.py"))
        .arg("--out")
        .arg(&out_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("python make_fixture.py starts");
    assert!(status.success(), "make_fixture.py must succeed");
    let rgba =
        std::fs::read(out_dir.join("synthetic_ui.rgba8")).expect("synthetic RGBA8 fixture exists");
    let truth: Value =
        serde_json::from_slice(&std::fs::read(out_dir.join("synthetic_ui.truth.json")).unwrap())
            .unwrap();
    let _ = std::fs::remove_dir_all(&out_dir);
    (rgba, truth)
}

fn probe_python_environment() -> Value {
    let script = concat!(
        "import json, platform, sys, time; ",
        "print(json.dumps({'os': platform.platform(), 'python': sys.version.split()[0], ",
        "'generated_at_utc': time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime())}, separators=(',', ':')))"
    );
    let output = Command::new(python_program())
        .args(["-c", script])
        .output()
        .expect("python environment probe starts");
    assert!(output.status.success(), "python environment probe failed");
    serde_json::from_slice(&output.stdout).expect("python environment probe emits JSON")
}

fn percentile(sorted: &[f64], q: f64) -> f64 {
    let rank = (q * sorted.len() as f64).ceil() as usize;
    sorted[rank.saturating_sub(1).min(sorted.len().saturating_sub(1))]
}

fn stats(values: &[f64]) -> Value {
    assert!(!values.is_empty());
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).expect("finite timing values"));
    let mean = sorted.iter().sum::<f64>() / sorted.len() as f64;
    json!({
        "min": round3(sorted[0]),
        "p50": round3(percentile(&sorted, 0.5)),
        "p95": round3(percentile(&sorted, 0.95)),
        "max": round3(*sorted.last().unwrap()),
        "mean": round3(mean),
    })
}

fn run_values(runs: &[Value], field: &str) -> Vec<f64> {
    runs.iter()
        .map(|run| {
            run[field]
                .as_f64()
                .unwrap_or_else(|| panic!("run field {field} is numeric: {run}"))
        })
        .collect()
}

fn memory_values(runs: &[Value], field: &str) -> Vec<f64> {
    runs.iter()
        .map(|run| {
            run["memory"][field]
                .as_f64()
                .unwrap_or_else(|| panic!("memory field {field} is numeric: {run}"))
        })
        .collect()
}

#[test]
#[ignore = "needs local CUDA GPU, EasyOCR 1.7.2 + cached ~/.EasyOCR/model, Pillow and Python 3.14"]
fn real_gpu_one_worker_serves_six_sequential_recognitions_without_restart() {
    let (pixels, truth) = write_synthetic_fixture();
    assert_eq!(pixels.len(), 960 * 540 * 4);
    let ground_truth: Vec<String> = truth["texts"]
        .as_array()
        .expect("truth texts array")
        .iter()
        .map(|value| value.as_str().unwrap().to_owned())
        .collect();
    let expected: BTreeSet<String> = ground_truth.iter().cloned().collect();
    assert_eq!(expected.len(), 5, "synthetic fixture ground truth");

    let config = OcrConfig::new(repo_path("tools/local_ocr/ocr_worker.py"))
        .python_program(python_program())
        .with_vram_budget_mib(1024)
        .with_timeouts_ms(60_000, 30_000);
    let spawn_started = Instant::now();
    let mut worker = OcrWorker::spawn(config, None).expect("real CUDA OCR worker must start");
    let spawn_wall_ms = elapsed_ms(spawn_started.elapsed());
    let ready = worker.ready().clone();
    assert_eq!(ready["engine"], "easyocr");
    assert_eq!(ready["engine_version"], "1.7.2");
    assert_eq!(ready["device"], "cuda:0");
    assert_eq!(ready["vram"]["budget_mib"], 1024);
    let load_ms = ready["load_ms"]
        .as_f64()
        .expect("ready line reports load_ms");
    assert!(load_ms > 0.0, "real model load time is reported: {load_ms}");

    // All six calls use this one handle. No spawn happens inside the loop.
    let mut runs = Vec::new();
    for index in 0..WARM_RUNS {
        let request_id = format!("warm-{index}");
        let generation = index + 1;
        let expires_at_ms = wall_clock_ms() + 60_000;
        let request = OcrRequest {
            request_id: &request_id,
            generation,
            expires_at_ms,
            frame: OcrFrame {
                width: 960,
                height: 540,
                rgba: &pixels,
            },
        };
        let started = Instant::now();
        let outcome = worker.recognize(&request, None).unwrap_or_else(|error| {
            panic!("warm recognize {index} failed on the real worker: {error:?}")
        });
        let wall_ms = elapsed_ms(started.elapsed());
        let result = match outcome {
            OcrOutcome::Recognized(result) => result,
            other => panic!("warm recognize {index} did not return a result: {other:?}"),
        };
        assert_eq!(result.request_id, request_id);
        assert_eq!(result.generation, generation);
        assert_eq!(result.expires_at_ms, expires_at_ms);
        assert_eq!((result.width, result.height), (960, 540));
        assert!(
            result.completed_at_ms < expires_at_ms,
            "completed inside validity"
        );
        assert!(wall_clock_ms() < expires_at_ms, "still in time on delivery");
        assert_eq!(
            result.regions.len(),
            5,
            "run {index} regions: {:?}",
            result.regions
        );
        for region in &result.regions {
            assert!(
                (0.0..=1.0).contains(&region.confidence),
                "confidence bounds: {region:?}"
            );
            assert_eq!(region.bbox.len(), 4, "four bbox points: {region:?}");
            for [x, y] in &region.bbox {
                assert!(
                    *x >= 0.0 && *x <= 960.0 && *y >= 0.0 && *y <= 540.0,
                    "bbox inside frame: {region:?}"
                );
            }
        }
        let texts: Vec<String> = result
            .regions
            .iter()
            .map(|region| region.text.clone())
            .collect();
        let observed: BTreeSet<String> = texts.iter().cloned().collect();
        let all_exact = observed == expected;
        assert!(
            all_exact,
            "run {index} texts differ from synthetic ground truth: {texts:?}"
        );
        let region_count = result.regions.len();
        let memory = result.memory.clone();
        runs.push(json!({
            "run": index,
            "request_id": request_id,
            "generation": generation,
            "wall_ms": wall_ms,
            "inference_ms": round3(result.latency_ms),
            "memory": memory,
            "region_count": region_count,
            "texts": texts,
            "all_exact": all_exact,
        }));
    }

    let wall = run_values(&runs, "wall_ms");
    let inference = run_values(&runs, "inference_ms");
    let warm_wall = wall[1..].to_vec();
    let warm_inference = inference[1..].to_vec();
    let peak = memory_values(&runs, "peak_allocated_mib");
    let reserved = memory_values(&runs, "reserved_mib");
    let allocated = memory_values(&runs, "allocated_mib");
    let free = memory_values(&runs, "free_mib");
    let memory_summary = |values: &[f64]| {
        json!({
            "first": round3(values[0]),
            "warm_min": round3(values[1..].iter().copied().fold(f64::INFINITY, f64::min)),
            "warm_max": round3(values[1..].iter().copied().fold(f64::NEG_INFINITY, f64::max)),
            "last": round3(*values.last().unwrap()),
        })
    };
    let summary = json!({
        "runs": WARM_RUNS,
        "spawn_count": 1,
        "respawn_between_requests": false,
        "all_runs_exact": runs.iter().all(|run| run["all_exact"].as_bool() == Some(true)),
        "first_run_wall_ms": round3(wall[0]),
        "warm_wall_ms": warm_wall,
        "warm_wall_stats_ms": stats(&warm_wall),
        "all_wall_stats_ms": stats(&wall),
        "warm_inference_stats_ms": stats(&warm_inference),
        "region_counts": runs.iter().map(|run| run["region_count"].clone()).collect::<Vec<_>>(),
        "memory_mib": {
            "peak_allocated": memory_summary(&peak),
            "reserved": memory_summary(&reserved),
            "allocated": memory_summary(&allocated),
            "free": memory_summary(&free),
        },
        "spawn_wall_ms": spawn_wall_ms,
        "load_ms": load_ms,
    });

    let python_env = probe_python_environment();
    let evidence = json!({
        "evidence": "local_ocr_rust_bridge_warm_reuse_gpu",
        "protocol": 1,
        "build_profile": if cfg!(debug_assertions) { "debug" } else { "release" },
        "generated_at_utc": python_env["generated_at_utc"],
        "fixture": "synthetic deterministic Pillow UI 960x540; no user capture; raw pixels kept in memory only",
        "environment": {
            "os": python_env["os"],
            "python": python_env["python"],
            "torch": ready["torch_version"],
            "easyocr": ready["engine_version"],
            "cuda_runtime": ready["cuda_version"],
            "device_name": ready["device_name"],
        },
        "worker": ready,
        "ground_truth": ground_truth,
        "runs": runs,
        "summary": summary,
    });

    if let Some(path) = std::env::var_os("HR_LOCAL_OCR_WARM_EVIDENCE_OUT") {
        let path = PathBuf::from(path);
        let mut bytes = serde_json::to_vec_pretty(&evidence).expect("serialize warm evidence");
        bytes.push(b'\n');
        std::fs::write(&path, bytes)
            .expect("write warm evidence JSON to HR_LOCAL_OCR_WARM_EVIDENCE_OUT");
    }
    println!("OCR_WARM_EVIDENCE_JSON={}", evidence);

    drop(worker);
}
