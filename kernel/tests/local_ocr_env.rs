//! Child-environment isolation test for the local OCR bridge.
//!
//! This integration target deliberately contains ONE test. Process-wide env
//! mutation is safe here because Cargo runs each integration target in its own
//! process and no other test shares this process; other targets (for example
//! local_ocr_bridge) are separate processes and need no --test-threads=1.
//! Please keep this file single-test if adding cases.

use hyperreactor_kernel::local_ocr::{OcrConfig, OcrWorker};
use std::path::{Path, PathBuf};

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
fn unique_temp_path(tag: &str, ext: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("{tag}-{}-{nanos}.{ext}", std::process::id()))
}

#[test]
fn worker_child_environment_is_scrubbed_in_the_real_subprocess() {
    let dump = unique_temp_path("hr-local-ocr-env-dump", "json");
    let _ = std::fs::remove_file(&dump);
    let canaries = [
        (
            "HR_LOCAL_OCR_TEST_SECRET_CANARY",
            "should-never-reach-the-child",
        ),
        ("PYTHONPATH", "C:\\attacker-pythonpath"),
        ("PYTHONSTARTUP", "C:\\attacker-startup.py"),
    ];
    let previous: Vec<(&str, Option<std::ffi::OsString>)> = canaries
        .iter()
        .map(|(key, _)| (*key, std::env::var_os(key)))
        .collect();
    // SAFETY: this integration target contains exactly one #[test], so Cargo
    // runs it in its own process with no concurrent test thread observing these
    // temporary process-wide variables. Other integration targets are separate
    // processes. The bridge scrubs these names before spawning the worker, and
    // previous values are restored immediately after spawn returns.
    unsafe {
        for (key, value) in canaries {
            std::env::set_var(key, value);
        }
    }
    let config = fake_extra(
        fake_config("ok", 0),
        &["--dump-env", dump.to_str().unwrap()],
    );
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
    assert!(
        has("PATH"),
        "PATH is kept for executable/DLL lookup: {names:?}"
    );
    if cfg!(windows) {
        assert!(has("SYSTEMROOT"), "Windows SYSTEMROOT is kept: {names:?}");
        assert!(
            has("TEMP") && has("TMP"),
            "Windows temp dirs are kept: {names:?}"
        );
    }
    assert!(
        has("PYTHONIOENCODING") && has("PYTHONUTF8"),
        "fixed UTF-8 Python settings are present"
    );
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
        assert!(
            !has(forbidden),
            "child environment must not contain {forbidden}: {names:?}"
        );
    }
    drop(worker);
    let _ = std::fs::remove_file(&dump);
}
