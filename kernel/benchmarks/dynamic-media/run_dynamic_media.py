#!/usr/bin/env python3
"""One-command reproduction of the dynamic-media benchmark.

Steps (run from anywhere; paths resolve from this file):

  1. synth_ui.py       -> <work>/corpus/{manifest.json, frames/**.rgba}
  2. cargo run ... --example bench_dynamic_media
                       -> results/raw_measurements.json and <work>/ppm/*.ppm
  3. ocr_eval.py       -> results/raw_ocr.json (local cached EasyOCR, CUDA by default)
  4. analyze.py        -> results/summary_*.csv, report_tables.md, docs figures
  5. environment.json  -> OS/CPU/GPU/toolchain details for this machine

Defaults: work dir target/dynamic-media-bench (gitignored), results and figures
in the tracked benchmark directory.  Use --skip-synth/--skip-ocr/--skip-build
to reuse earlier stage output.

Example:
  python kernel/benchmarks/dynamic-media/run_dynamic_media.py --device cuda
"""
from __future__ import annotations

import argparse
import ctypes
import datetime as dt
import json
import os
import platform
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[2]  # kernel/benchmarks/dynamic-media -> repo root
DEFAULT_WORK = REPO / "target" / "dynamic-media-bench"
DEFAULT_RESULTS = HERE / "results"
DEFAULT_FIGURES = REPO / "docs" / "figures" / "dynamic-media"


def run(command, cwd=REPO, timeout=None):
    print("$", " ".join(str(part) for part in command), flush=True)
    started = time.time()
    completed = subprocess.run([str(part) for part in command], cwd=str(cwd), timeout=timeout)
    if completed.returncode != 0:
        raise SystemExit(f"command failed with exit code {completed.returncode}: {' '.join(str(p) for p in command)}")
    return time.time() - started


def capture(command, timeout=30):
    try:
        return subprocess.run(command, capture_output=True, text=True, timeout=timeout, check=False).stdout.strip()
    except Exception as error:  # environment probes are best-effort, recorded with their failure
        return f"<unavailable: {type(error).__name__}: {error}>"


def package_version(name):
    try:
        from importlib import metadata

        return metadata.version(name)
    except Exception:
        return None


def total_ram_bytes():
    if os.name == "nt":
        class MemoryStatusEx(ctypes.Structure):
            _fields_ = [
                ("dwLength", ctypes.c_ulong), ("dwMemoryLoad", ctypes.c_ulong),
                ("ullTotalPhys", ctypes.c_ulonglong), ("ullAvailPhys", ctypes.c_ulonglong),
                ("ullTotalPageFile", ctypes.c_ulonglong), ("ullAvailPageFile", ctypes.c_ulonglong),
                ("ullTotalVirtual", ctypes.c_ulonglong), ("ullAvailVirtual", ctypes.c_ulonglong),
                ("ullAvailExtendedVirtual", ctypes.c_ulonglong),
            ]

        status = MemoryStatusEx()
        status.dwLength = ctypes.sizeof(MemoryStatusEx)
        if ctypes.windll.kernel32.GlobalMemoryStatusEx(ctypes.byref(status)):
            return int(status.ullTotalPhys)
    try:
        for line in Path("/proc/meminfo").read_text().splitlines():
            if line.startswith("MemTotal:"):
                return int(line.split()[1]) * 1024
    except Exception:
        pass
    return None


def collect_environment(results: Path, work: Path) -> None:
    environment = {
        "captured_at_local": dt.datetime.now().astimezone().isoformat(timespec="seconds"),
        "os": platform.platform(),
        "os_system": platform.system(),
        "os_release": platform.release(),
        "os_version": platform.version(),
        "machine": platform.machine(),
        "cpu_model": platform.processor(),
        "ram_total_bytes": total_ram_bytes(),
        "python": sys.version.split()[0],
        "python_executable": sys.executable,
        "packages": {name: package_version(name) for name in ["easyocr", "torch", "torchvision", "numpy", "pillow", "matplotlib"]},
        "rustc": capture(["rustc", "--version"]),
        "cargo": capture(["cargo", "--version"]),
        "git_head": capture(["git", "rev-parse", "HEAD"]),
        "git_branch": capture(["git", "rev-parse", "--abbrev-ref", "HEAD"]),
        "git_status_short": capture(["git", "status", "--short"]),
    }
    if os.name == "nt":
        environment["cpu_model"] = capture(["powershell", "-NoProfile", "-Command", "(Get-CimInstance Win32_Processor).Name"])
        cores = capture(["powershell", "-NoProfile", "-Command", "(Get-CimInstance Win32_Processor).NumberOfCores"])
        logic = capture(["powershell", "-NoProfile", "-Command", "(Get-CimInstance Win32_Processor).NumberOfLogicalProcessors"])
        environment["cpu_physical_cores"] = int(cores) if cores.isdigit() else cores
        environment["cpu_logical_processors"] = int(logic) if logic.isdigit() else logic
    else:
        environment["cpu_physical_cores"] = None
        environment["cpu_logical_processors"] = os.cpu_count()
    nvidia = capture(["nvidia-smi", "--query-gpu=name,memory.total,driver_version,compute_cap", "--format=csv,noheader,nounits"])
    if nvidia and not nvidia.startswith("<unavailable"):
        gpus = []
        for line in nvidia.splitlines():
            parts = [part.strip() for part in line.split(",")]
            if len(parts) >= 4:
                gpus.append({"name": parts[0], "memory_total_mib": parts[1], "driver_version": parts[2], "compute_capability": parts[3]})
        environment["gpus_nvidia_smi"] = gpus
    environment["disk_free_bytes_D"] = None
    try:
        environment["disk_free_bytes_D"] = __import__("shutil").disk_usage(work.anchor or REPO.anchor).free
    except Exception:
        pass
    raw_meta = results / "raw_measurements.json"
    if raw_meta.exists():
        try:
            meta = json.loads(raw_meta.read_text(encoding="utf-8")).get("meta", {})
            environment["bench_meta_selected"] = {
                key: meta.get(key) for key in ["schema", "profile", "encodings", "counts", "repeats", "warmups_per_condition", "jpeg_quality", "timing_boundary", "frame_age_boundary", "started_unix_s"]
            }
        except Exception as error:
            environment["bench_meta_error"] = str(error)
    raw_ocr = results / "raw_ocr.json"
    if raw_ocr.exists():
        try:
            ocr_meta = json.loads(raw_ocr.read_text(encoding="utf-8")).get("meta", {})
            environment["ocr_meta_selected"] = {
                key: ocr_meta.get(key) for key in [
                    "tool", "easyocr_version", "torch_version", "torch_cuda_version", "device", "cuda_available",
                    "gpu_name", "gpu_total_memory_bytes", "reader_languages", "download_enabled", "reader_load_s",
                    "model_cache", "readtext_kwargs", "note",
                ]
            }
        except Exception as error:
            environment["ocr_meta_error"] = str(error)
    raw_request = results / "raw_request_budget.json"
    if raw_request.exists():
        try:
            request_meta = json.loads(raw_request.read_text(encoding="utf-8")).get("meta", {})
            environment["request_bench_meta_selected"] = {
                key: request_meta.get(key) for key in [
                    "schema", "profile", "scene", "encodings", "requested_images", "repeats", "warmups_per_config",
                    "jpeg_quality", "cadence_us", "started_unix_s", "finished_unix_s", "budget_semantics",
                    "timing_boundary", "age_boundary",
                ]
            }
        except Exception as error:
            environment["request_bench_meta_error"] = str(error)
    (results / "environment.json").write_text(json.dumps(environment, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")
    print("wrote", results / "environment.json")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--work-dir", default=str(DEFAULT_WORK))
    parser.add_argument("--results", default=str(DEFAULT_RESULTS))
    parser.add_argument("--figures", default=str(DEFAULT_FIGURES))
    parser.add_argument("--counts", default="2,4,8,16")
    parser.add_argument("--repeats", type=int, default=5)
    parser.add_argument("--warmups", type=int, default=1)
    parser.add_argument("--quality", type=int, default=90)
    parser.add_argument("--jobs", type=int, default=4, help="cargo -j value; default keeps room for other benchmark jobs")
    parser.add_argument("--device", choices=["cuda", "cpu"], default="cuda")
    parser.add_argument("--skip-synth", action="store_true")
    parser.add_argument("--skip-build", action="store_true")
    parser.add_argument("--skip-ocr", action="store_true")
    parser.add_argument("--skip-analyze", action="store_true")
    parser.add_argument("--environment-only", action="store_true")
    args = parser.parse_args()

    work = Path(args.work_dir).resolve()
    results = Path(args.results).resolve()
    figures = Path(args.figures).resolve()
    corpus = work / "corpus"
    ppm = work / "ppm"
    results.mkdir(parents=True, exist_ok=True)
    work.mkdir(parents=True, exist_ok=True)

    if args.environment_only:
        collect_environment(results, work)
        return

    if not args.skip_synth:
        run([sys.executable, HERE / "synth_ui.py", "--out", corpus])
    if not args.skip_build:
        run([
            "cargo", "run", "--offline", "--locked", "--manifest-path", REPO / "kernel" / "Cargo.toml",
            "--all-features", "--release", "--example", "bench_dynamic_media", "-j", args.jobs, "--",
            "--manifest", corpus / "manifest.json", "--out", results / "raw_measurements.json",
            "--emit", ppm, "--counts", args.counts, "--repeats", args.repeats,
            "--warmups", args.warmups, "--quality", args.quality,
        ], timeout=None)
    if not args.skip_ocr:
        run([
            sys.executable, HERE / "ocr_eval.py", "--measurements", results / "raw_measurements.json",
            "--images", ppm, "--out", results / "raw_ocr.json", "--device", args.device,
        ])
    if not args.skip_analyze:
        run([
            sys.executable, HERE / "analyze.py", "--measurements", results / "raw_measurements.json",
            "--ocr", results / "raw_ocr.json", "--out-dir", results, "--figures", figures, "--images", ppm,
        ])
    collect_environment(results, work)
    print("dynamic-media benchmark complete")


if __name__ == "__main__":
    main()
