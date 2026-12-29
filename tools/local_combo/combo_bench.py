#!/usr/bin/env python3
"""Local OCR + local ASR co-residency benchmark and GPU-budget refusal driver.

This tool is additive evidence infrastructure.  It does not modify the OCR worker
(tools/local_ocr) or the audio worker (tools/local_audio) and it does not call
any network/cloud API.  It starts the two real workers as child processes, keeps
both resident, sends real synthetic inputs over their documented JSONL protocols,
and samples whole-GPU nvidia-smi memory plus per-process RSS/CPU through psutil.

All cache/model locations come from arguments or environment variables:

  HR_LOCAL_AUDIO_CACHE       audio cache root: models/, audio/, venv/
  HR_AUDIO_CUDA_LIBS_DIR     directory with CUDA 12 cuBLAS/cuDNN DLLs (torch/lib)
  HR_LOCAL_OCR_MODEL_DIR     optional EasyOCR model directory (default ~/.EasyOCR/model)
  HR_OCR_PYTHON              optional Python executable for the OCR worker (default: python)
  HR_AUDIO_PYTHON            optional Python executable for the audio venv
                             (default: <cache>/venv/Scripts/python.exe or venv/bin/python)

No username, home path or credential is embedded in this file.  Evidence written
by this script is scrubbed of absolute cache/model paths before serialisation.

Usage:
  python tools/local_combo/combo_bench.py residency --alt-rounds 20 --conc-rounds 30
  python tools/local_combo/combo_bench.py refusals
  python tools/local_combo/token_estimate.py
"""
from __future__ import annotations

import argparse
import base64
import csv
import hashlib
import json
import math
import os
import platform
import queue
import re
import shutil
import subprocess
import sys
import threading
import time
import wave
from collections import deque
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parents[2]
OCR_DIR = REPO_ROOT / "tools" / "local_ocr"
AUDIO_DIR = REPO_ROOT / "tools" / "local_audio"
COMBO_DIR = REPO_ROOT / "tools" / "local_combo"
DEFAULT_OUT_DIR = REPO_ROOT / "tools" / "local_combo" / "evidence"
DEFAULT_TAG = "2026-12-29"

MIB = 1024 * 1024
VRAM_TARGET_GIB = 5.5
VRAM_TARGET_MIB_BINARY = round(VRAM_TARGET_GIB * 1024, 1)      # 5632 MiB
VRAM_TARGET_MIB_DECIMAL = round(5.5e9 / MIB, 1)                 # 5245.2 MiB

ASR_EXPECTED = "Please open the settings and check the network status."
CREATE_NO_WINDOW = getattr(subprocess, "CREATE_NO_WINDOW", 0)


def utc_now(ts: float | None = None) -> str:
    t = time.time() if ts is None else ts
    return datetime.fromtimestamp(t, timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for block in iter(lambda: fh.read(1 << 20), b""):
            h.update(block)
    return h.hexdigest()


def percentile(values: list[float], q: float) -> float:
    ordered = sorted(values)
    if not ordered:
        raise ValueError("empty values")
    index = min(len(ordered) - 1, max(0, math.ceil(q * len(ordered)) - 1))
    return ordered[index]


def summarize(values: list[float]) -> dict[str, Any]:
    if not values:
        return {"n": 0, "min": None, "mean": None, "p50": None, "p95": None, "p99": None, "max": None}
    ordered = sorted(values)
    return {
        "n": len(ordered),
        "min": round(ordered[0], 3),
        "mean": round(sum(ordered) / len(ordered), 3),
        "p50": round(percentile(ordered, 0.50), 3),
        "p95": round(percentile(ordered, 0.95), 3),
        "p99": round(percentile(ordered, 0.99), 3),
        "max": round(ordered[-1], 3),
    }


def levenshtein(a: str, b: str) -> int:
    previous = list(range(len(b) + 1))
    for i, ca in enumerate(a, 1):
        current = [i]
        for j, cb in enumerate(b, 1):
            current.append(min(previous[j] + 1, current[j - 1] + 1, previous[j - 1] + (ca != cb)))
        previous = current
    return previous[-1]


def normalize_speech(text: str) -> str:
    return re.sub(r"[^a-z0-9]+", " ", text.lower()).strip()


def write_json(path: Path, obj: Any) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(obj, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")


def gpu_query() -> dict[str, Any]:
    """Whole-GPU nvidia-smi snapshot.  Shared-GPU signal, not per-process accounting.

    ``free_mib`` here is the raw ``memory.free`` field, not ``total - used``:
    nvidia-smi used+free may sum to less than total (reserved/unreported MiB).
    Upstream ASR stats derive their own free_mib as total_mib - system_used_mib,
    so never mix the two free-memory definitions.  The target check uses used only.
    """
    try:
        out = subprocess.check_output(
            [
                "nvidia-smi",
                "--query-gpu=memory.used,memory.free,utilization.gpu,memory.total",
                "--format=csv,noheader,nounits",
            ],
            text=True,
            timeout=10,
            creationflags=CREATE_NO_WINDOW,
        )
        first = out.strip().splitlines()[0]
        parts = [p.strip() for p in first.split(",")[:4]]
        return {
            "used_mib": float(parts[0]),
            "free_mib": float(parts[1]),
            "utilization_gpu_pct": float(parts[2]),
            "total_mib": float(parts[3]),
            "utc": utc_now(),
        }
    except Exception as error:  # noqa: BLE001 - reported in evidence
        return {"error": f"{type(error).__name__}: {str(error)[:200]}", "utc": utc_now()}


class Config:
    def __init__(self, args: argparse.Namespace):
        self.cache_dir = Path(args.audio_cache_dir or os.environ.get("HR_LOCAL_AUDIO_CACHE") or "").expanduser()
        self.cuda_libs_dir = Path(args.cuda_libs_dir or os.environ.get("HR_AUDIO_CUDA_LIBS_DIR") or "").expanduser()
        raw_ocr_model = args.ocr_model_dir or os.environ.get("HR_LOCAL_OCR_MODEL_DIR") or "~/.EasyOCR/model"
        self.ocr_model_dir = Path(raw_ocr_model).expanduser()
        self.ocr_python = args.ocr_python or os.environ.get("HR_OCR_PYTHON") or "python"
        self.audio_python = args.audio_python or os.environ.get("HR_AUDIO_PYTHON") or ""
        self.wav = Path(args.wav).expanduser() if args.wav else self.cache_dir / "audio" / "sapi-en-open-settings.wav"
        self.ocr_budget_mib = int(args.ocr_budget_mib)
        self.asr_budget_mib = int(args.asr_budget_mib)
        self.out_dir = Path(args.out_dir).expanduser().resolve()
        self.tag = args.tag
        self.asr_transport = getattr(args, "asr_transport", "upstream")
        if self.asr_transport not in ("upstream", "driver"):
            raise SystemExit("--asr-transport must be 'upstream' (fixed serve-jsonl) or 'driver' (pre-fix additive driver)")
        self._validate()

    def _validate(self) -> None:
        missing = []
        if not str(self.cache_dir) or not self.cache_dir.is_dir():
            raise SystemExit("set --audio-cache-dir or HR_LOCAL_AUDIO_CACHE to the external audio cache")
        if not str(self.cuda_libs_dir) or not self.cuda_libs_dir.is_dir():
            raise SystemExit("set --cuda-libs-dir or HR_AUDIO_CUDA_LIBS_DIR to the CUDA 12 runtime DLL directory")
        if not self.audio_python:
            candidate_win = self.cache_dir / "venv" / "Scripts" / "python.exe"
            candidate_posix = self.cache_dir / "venv" / "bin" / "python"
            self.audio_python = str(candidate_win if candidate_win.exists() else candidate_posix)
        for label, p in [
            ("OCR worker", OCR_DIR / "ocr_worker.py"),
            ("audio package", AUDIO_DIR / "local_audio" / "__init__.py"),
            ("audio python", Path(self.audio_python)),
            ("CUDA libs dir", self.cuda_libs_dir),
            ("OCR model dir", self.ocr_model_dir),
            ("WAV input", self.wav),
        ]:
            if not p.exists():
                missing.append(f"{label}: {p}")
        if missing:
            raise SystemExit("missing required paths:\n  " + "\n  ".join(missing))
        for name in ("craft_mlt_25k.pth", "zh_sim_g2.pth"):
            if not (self.ocr_model_dir / name).is_file():
                raise SystemExit(f"missing cached EasyOCR model file {name} in OCR model dir")
        if not self.wav.is_file():
            raise SystemExit("WAV input does not exist: " + str(self.wav))

    def display(self) -> dict[str, Any]:
        home = Path.home()
        model_display = "~/" + str(self.ocr_model_dir.relative_to(home)).replace(os.sep, "/") if self._is_under(self.ocr_model_dir, home) else "<HR_LOCAL_OCR_MODEL_DIR>"
        return {
            "audio_cache": "<HR_LOCAL_AUDIO_CACHE>",
            "cuda_libs_dir": "<HR_AUDIO_CUDA_LIBS_DIR>",
            "ocr_model_dir": model_display,
            "ocr_python": self.ocr_python if self.ocr_python == "python" else "<HR_OCR_PYTHON>",
            "audio_python": "<HR_AUDIO_CACHE>/venv/.../python",
            "wav": "<HR_LOCAL_AUDIO_CACHE>/audio/" + self.wav.name,
            "ocr_budget_mib": self.ocr_budget_mib,
            "asr_budget_mib": self.asr_budget_mib,
        }

    @staticmethod
    def _is_under(path: Path, parent: Path) -> bool:
        try:
            path.resolve().relative_to(parent.resolve())
            return True
        except Exception:
            return False

    def scrub(self, value: str) -> str:
        replacements: list[tuple[str, str]] = []
        for raw, placeholder in [
            (str(self.cache_dir), "<HR_LOCAL_AUDIO_CACHE>"),
            (str(self.cache_dir.resolve()), "<HR_LOCAL_AUDIO_CACHE>"),
            (str(self.cuda_libs_dir), "<HR_AUDIO_CUDA_LIBS_DIR>"),
            (str(self.cuda_libs_dir.resolve()), "<HR_AUDIO_CUDA_LIBS_DIR>"),
            (str(self.ocr_model_dir), "~/.EasyOCR/model" if Config._is_under(self.ocr_model_dir, Path.home()) else "<HR_LOCAL_OCR_MODEL_DIR>"),
            (str(self.ocr_model_dir.resolve()), "~/.EasyOCR/model" if Config._is_under(self.ocr_model_dir, Path.home()) else "<HR_LOCAL_OCR_MODEL_DIR>"),
            (str(self.wav), "<WAV_INPUT>"),
            (str(self.wav.resolve()), "<WAV_INPUT>"),
            (str(self.out_dir), "<EVIDENCE_DIR>"),
            (str(REPO_ROOT), "<REPO>"),
        ]:
            replacements.append((raw, placeholder))
        home = str(Path.home())
        if home:
            replacements.append((home, "~"))
        replacements.sort(key=lambda item: len(item[0]), reverse=True)
        text = value
        for raw, placeholder in replacements:
            if not raw:
                continue
            text = text.replace(raw, placeholder)
            text = text.replace(raw.replace("\\", "/"), placeholder)
        return text

    def scrub_obj(self, obj: Any) -> Any:
        if isinstance(obj, str):
            return self.scrub(obj)
        if isinstance(obj, list):
            return [self.scrub_obj(x) for x in obj]
        if isinstance(obj, dict):
            return {k: self.scrub_obj(v) for k, v in obj.items()}
        return obj

    def child_env(self, extra: dict[str, str] | None = None) -> dict[str, str]:
        env = os.environ.copy()
        env["PYTHONUTF8"] = "1"
        env["PYTHONIOENCODING"] = "utf-8"
        if extra:
            env.update(extra)
        return env

    def ocr_argv(self, budget_mib: int) -> list[str]:
        return [
            self.ocr_python,
            str(OCR_DIR / "ocr_worker.py"),
            "--vram-budget-mib", str(budget_mib),
            "--model-dir", str(self.ocr_model_dir),
            "--languages", "ch_sim,en",
        ]

    def asr_driver_argv(self, budget_mib: int | None) -> list[str]:
        """Additive resident-backend driver (used for the pre-fix 617c1892 canonical run).

        The old upstream serve-jsonl closed its pipeline after the first transcribe;
        asr_resident_driver.py kept one upstream FasterWhisperBackend loaded and
        created a fresh upstream LocalAudioWorker/SileroVad per transcribe.
        """
        argv = [
            self.audio_python, str(COMBO_DIR / "asr_resident_driver.py"),
            "--asr", "faster-whisper", "--device", "cuda", "--model", "tiny",
            "--cache-dir", str(self.cache_dir),
            "--cuda-libs-dir", str(self.cuda_libs_dir),
            "--language", "en",
        ]
        if budget_mib is not None:
            argv.extend(["--gpu-budget-mib", str(budget_mib)])
        return argv

    def asr_argv(self, budget_mib: int | None) -> list[str]:
        """Co-residency ASR worker: fixed upstream serve-jsonl by default.

        After merging local-audio-stream 178e43d9 the unmodified upstream CLI
        reuses one resident backend with a fresh VAD/pipeline per transcribe.
        Passing --asr-transport driver selects the pre-fix additive driver for
        reproducing the original 617c1892 evidence.
        """
        if self.asr_transport == "driver":
            return self.asr_driver_argv(budget_mib)
        return self.asr_upstream_argv(budget_mib)

    def asr_upstream_argv(self, budget_mib: int | None) -> list[str]:
        """Unmodified upstream `python -m local_audio serve-jsonl` command (refusal tests)."""
        argv = [
            self.audio_python, "-m", "local_audio", "serve-jsonl",
            "--asr", "faster-whisper", "--device", "cuda", "--model", "tiny",
            "--cache-dir", str(self.cache_dir),
            "--cuda-libs-dir", str(self.cuda_libs_dir),
            "--language", "en",
        ]
        if budget_mib is not None:
            argv.extend(["--gpu-budget-mib", str(budget_mib)])
        return argv

    def argv_display(self, argv: list[str]) -> list[str]:
        return [self.scrub(x) for x in argv]


class WorkerExitError(RuntimeError):
    def __init__(self, role: str, message: str, code: int | None = None):
        super().__init__(message)
        self.role = role
        self.code = code


class JsonLineWorker:
    """One resident JSONL child with an async stdout/stderr reader.

    One JSON request is in flight at a time per worker (both real workers are
    sequential); callers in separate threads use separate workers.
    """

    def __init__(self, role: str, argv: list[str], cwd: Path, env: dict[str, str]):
        self.role = role
        self.argv_display = argv  # already scrubbed by caller
        self.proc = subprocess.Popen(
            argv,
            cwd=str(cwd),
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            bufsize=1,
            creationflags=CREATE_NO_WINDOW,
        )
        self.pid = self.proc.pid
        self._q: queue.Queue = queue.Queue()
        self._stderr: deque[str] = deque(maxlen=300)
        self._request_lock = threading.Lock()
        self.non_json_stdout: list[str] = []
        self._stdout_thread = threading.Thread(target=self._read_stdout, daemon=True)
        self._stderr_thread = threading.Thread(target=self._read_stderr, daemon=True)
        self._stdout_thread.start()
        self._stderr_thread.start()

    def _read_stdout(self) -> None:
        try:
            for line in self.proc.stdout:  # type: ignore[union-attr]
                self._q.put(("line", line.rstrip("\r\n")))
        finally:
            self._q.put(("eof", None))

    def _read_stderr(self) -> None:
        try:
            for line in self.proc.stderr:  # type: ignore[union-attr]
                self._stderr.append(line.rstrip("\r\n"))
        except Exception:
            pass

    def send_obj(self, obj: dict[str, Any]) -> None:
        data = json.dumps(obj, ensure_ascii=False, separators=(",", ":")) + "\n"
        assert self.proc.stdin is not None
        self.proc.stdin.write(data)
        self.proc.stdin.flush()

    def next_message(self, timeout_s: float) -> dict[str, Any]:
        deadline = time.perf_counter() + timeout_s
        while True:
            remaining = deadline - time.perf_counter()
            if remaining <= 0:
                raise TimeoutError(f"{self.role} worker did not answer within {timeout_s}s")
            kind, value = self._q.get(timeout=remaining)
            if kind == "eof":
                code = self.proc.poll()
                if code is None:
                    try:
                        code = self.proc.wait(timeout=2)
                    except Exception:
                        code = None
                raise WorkerExitError(
                    self.role,
                    f"{self.role} worker stdout closed (exit={code})",
                    code,
                )
            text = str(value).strip()
            if not text:
                continue
            try:
                msg = json.loads(text)
            except json.JSONDecodeError:
                self.non_json_stdout.append(text[:1000])
                continue
            if isinstance(msg, dict):
                return msg
            self.non_json_stdout.append(text[:1000])

    def wait_for(self, predicate, timeout_s: float) -> dict[str, Any]:
        deadline = time.perf_counter() + timeout_s
        while True:
            remaining = deadline - time.perf_counter()
            if remaining <= 0:
                raise TimeoutError(f"{self.role} worker did not emit expected startup message within {timeout_s}s")
            msg = self.next_message(remaining)
            if predicate(msg):
                return msg
            self.non_json_stdout.append(json.dumps(msg, ensure_ascii=False)[:1000])

    def request(self, obj: dict[str, Any], timeout_s: float) -> dict[str, Any]:
        with self._request_lock:
            self.send_obj(obj)
            return self.next_message(timeout_s)

    def stderr_tail(self, limit: int = 60) -> list[str]:
        lines = list(self._stderr)
        return lines[-limit:]

    def shutdown_asr(self, timeout_s: float = 10.0) -> int | None:
        try:
            self.send_obj({"op": "shutdown"})
            self.next_message(timeout_s)
        except Exception:
            pass
        return self.reap(timeout_s)

    def shutdown_ocr(self, timeout_s: float = 10.0) -> int | None:
        try:
            self.send_obj({"type": "shutdown"})
        except Exception:
            pass
        return self.reap(timeout_s)

    def reap(self, timeout_s: float = 10.0) -> int | None:
        try:
            return self.proc.wait(timeout=timeout_s)
        except Exception:
            try:
                self.proc.kill()
            except Exception:
                pass
            try:
                return self.proc.wait(timeout=3)
            except Exception:
                return None

    def kill(self) -> int | None:
        try:
            self.proc.kill()
        except Exception:
            pass
        return self.reap(3)


def sampler_loop(state: dict[str, Any], state_lock: threading.Lock, samples: list[dict[str, Any]],
                 samples_lock: threading.Lock, procs: dict[str, Any], procs_lock: threading.Lock,
                 stop: threading.Event, t0: float, interval_s: float) -> None:
    import psutil  # imported in the sampler thread; harness needs psutil only here

    while not stop.is_set():
        started = time.perf_counter()
        utc_start_epoch_ms = time.time() * 1000.0
        mono_ms = round((started - t0) * 1000.0, 3)
        with state_lock:
            stage = state.get("stage", "")
        gpu = gpu_query()
        gpu_done = time.perf_counter()
        gpu_done_mono_ms = round((gpu_done - t0) * 1000.0, 3)
        utc_after_epoch_ms = time.time() * 1000.0
        with state_lock:
            stage_after = state.get("stage", "")
        # mono_ms/stage are the *pre-query* label; utc and psutil fields below are
        # read after nvidia-smi returns.  Boundary rows can therefore carry the
        # previous stage label while already including a just-spawned process.
        # New fields make this alignment explicit for future analysis.
        row: dict[str, Any] = {
            "utc": utc_now(),
            "utc_capture_lag_ms": round(utc_after_epoch_ms - utc_start_epoch_ms, 1),
            "mono_ms": mono_ms,
            "stage": stage,
            "stage_at_query_end": stage_after,
            "gpu_query_done_mono_ms": gpu_done_mono_ms,
            "gpu_query_latency_ms": round(gpu_done_mono_ms - mono_ms, 1),
            "gpu_used_mib": gpu.get("used_mib"),
            "gpu_free_mib": gpu.get("free_mib"),
            "gpu_util_pct": gpu.get("utilization_gpu_pct"),
            "gpu_total_mib": gpu.get("total_mib"),
            "gpu_error": gpu.get("error"),
        }
        with procs_lock:
            tracked = dict(procs)
        for role in ("ocr", "asr"):
            proc = tracked.get(role)
            if proc is None:
                continue
            try:
                # A Windows venv python.exe launcher can spawn the real interpreter as
                # a child process.  Sum the whole descendant tree so RSS/CPU belong to
                # the actual worker, not just the tiny launcher stub.
                root_pid = proc.pid
                members = [proc]
                try:
                    members.extend(proc.children(recursive=True))
                except Exception:
                    pass
                # Keep only Python interpreter processes in the tree.  The audio
                # worker calls nvidia-smi from stats() and Windows may attach a
                # conhost; those transient helpers are not the worker's memory.
                python_members = []
                for member in members:
                    try:
                        name = (member.name() or "").lower()
                    except Exception:
                        continue
                    if "python" in name:
                        python_members.append(member)
                if not python_members:
                    python_members = [proc]
                rss_bytes = 0
                cpu_user = 0.0
                cpu_system = 0.0
                threads = 0
                pids = []
                for member in python_members:
                    try:
                        mem = member.memory_info()
                        cpu = member.cpu_times()
                        rss_bytes += int(mem.rss)
                        cpu_user += float(cpu.user)
                        cpu_system += float(cpu.system)
                        threads += int(member.num_threads())
                        pids.append(int(member.pid))
                    except Exception:
                        continue
                if not pids:
                    continue
                row[f"{role}_pid"] = int(root_pid)
                row[f"{role}_pids"] = pids
                row[f"{role}_process_count"] = len(pids)
                row[f"{role}_rss_mib"] = round(rss_bytes / MIB, 2)
                row[f"{role}_cpu_user_s"] = round(cpu_user, 3)
                row[f"{role}_cpu_system_s"] = round(cpu_system, 3)
                row[f"{role}_num_threads"] = threads
            except Exception as error:  # process exiting etc.
                row[f"{role}_sample_error"] = type(error).__name__
        with samples_lock:
            samples.append(row)
        elapsed = time.perf_counter() - started
        sleep_s = max(0.0, interval_s - elapsed)
        if sleep_s:
            stop.wait(sleep_s)


def make_request_record(worker: str, phase: str, round_no: int, order: int, request_id: str) -> dict[str, Any]:
    return {
        "worker": worker, "phase": phase, "round": round_no, "order_in_round": order,
        "request_id": request_id,
    }


def run_residency(args: argparse.Namespace) -> int:
    cfg = Config(args)
    import psutil  # noqa: F401 - used via sampler + proc tracking
    if str(OCR_DIR) not in sys.path:
        sys.path.insert(0, str(OCR_DIR))
    from make_fixture import GROUND_TRUTH, HEIGHT, WIDTH, render_synthetic_ui, rgba8_bytes  # noqa: E402

    out_dir = cfg.out_dir
    out_dir.mkdir(parents=True, exist_ok=True)
    prefix = f"co-residency-{cfg.tag}"

    # ---------- inputs (synthetic only; no user capture/audio is copied) ----------
    image = render_synthetic_ui()
    raw = rgba8_bytes(image)
    assert len(raw) == WIDTH * HEIGHT * 4
    raw_sha = sha256_bytes(raw)
    b64 = base64.b64encode(raw).decode("ascii")
    with wave.open(str(cfg.wav), "rb") as wf:
        wav_info = {
            "file": cfg.wav.name,
            "sha256": sha256_file(cfg.wav),
            "bytes": cfg.wav.stat().st_size,
            "channels": wf.getnchannels(),
            "sample_width_bytes": wf.getsampwidth(),
            "sample_rate_hz": wf.getframerate(),
            "frames": wf.getnframes(),
            "duration_s": round(wf.getnframes() / float(wf.getframerate()), 3),
            "note": "synthetic Windows SAPI English TTS; no real microphone/voice recording",
        }
    inputs = {
        "ocr": {
            "fixture": "deterministic synthetic Pillow UI (tools/local_ocr/make_fixture.py); no user capture",
            "width": WIDTH, "height": HEIGHT, "format": "rgba8",
            "rgba8_bytes": len(raw), "rgba8_sha256": raw_sha,
            "base64_chars": len(b64),
            "ground_truth": list(GROUND_TRUTH),
        },
        "asr": {
            **wav_info,
            "expected_final_text": ASR_EXPECTED,
            "note": "3.535 s synthetic English SAPI TTS; expected text from the upstream audio evidence on the same WAV",
        },
    }

    # ---------- state ----------
    t0 = time.perf_counter()

    def mono_ms() -> float:
        return round((time.perf_counter() - t0) * 1000.0, 3)

    state: dict[str, Any] = {"stage": "setup"}
    state_lock = threading.Lock()
    procs: dict[str, Any] = {}
    procs_lock = threading.Lock()
    samples: list[dict[str, Any]] = []
    samples_lock = threading.Lock()
    markers: list[dict[str, Any]] = []
    stop = threading.Event()
    sampler = threading.Thread(target=sampler_loop, args=(state, state_lock, samples, samples_lock, procs, procs_lock, stop, t0, args.sampler_interval_ms / 1000.0), daemon=True)

    def mark(label: str) -> None:
        markers.append({"label": label, "mono_ms": mono_ms(), "utc": utc_now()})

    def set_stage(stage: str) -> None:
        with state_lock:
            state["stage"] = stage

    requests: list[dict[str, Any]] = []
    requests_lock = threading.Lock()
    warmups: list[dict[str, Any]] = []
    snapshots: dict[str, Any] = {}
    ocr: JsonLineWorker | None = None
    asr: JsonLineWorker | None = None
    ocr_ready: dict[str, Any] | None = None
    asr_ready: dict[str, Any] | None = None
    ocr_spawn_mono: float | None = None
    asr_spawn_mono: float | None = None
    ocr_ready_mono: float | None = None
    asr_ready_mono: float | None = None
    fatal_error: str | None = None
    final_asr_stats: dict[str, Any] | None = None
    exit_codes: dict[str, Any] = {}
    ocr_generation = 0

    def gpu_snapshot(label: str) -> None:
        g = gpu_query()
        snapshots[label] = {"utc": utc_now(), "mono_ms": mono_ms(), "gpu": g}

    def ocr_call(phase: str, round_no: int, order: int, timeout_s: float) -> dict[str, Any]:
        nonlocal ocr_generation
        assert ocr is not None and ocr_ready is not None
        ocr_generation += 1
        gen = ocr_generation
        request_id = f"ocr-{phase[:4]}-{round_no:03d}"
        req_record = make_request_record("ocr", phase, round_no, order, request_id)
        sent_wall = time.time()
        expires = int(sent_wall * 1000) + 120000
        request = {
            "type": "recognize", "request_id": request_id, "generation": gen,
            "expires_at_ms": expires,
            "image": {"format": "rgba8", "width": WIDTH, "height": HEIGHT, "data": b64},
        }
        sent_mono = mono_ms()
        started = time.perf_counter()
        try:
            response = ocr.request(request, timeout_s)
            client_ms = round((time.perf_counter() - started) * 1000.0, 3)
            recv_wall = time.time()
            recv_mono = mono_ms()
        except Exception as error:  # worker exit/timeout: record then propagate
            elapsed = round((time.perf_counter() - started) * 1000.0, 3)
            rec = {**req_record, "sent_utc": utc_now(sent_wall), "sent_mono_ms": sent_mono,
                   "client_latency_ms": elapsed, "success": False,
                   "status": "transport_error", "error": type(error).__name__ + ": " + str(error)[:300]}
            with requests_lock:
                requests.append(rec)
            raise
        status = response.get("status")
        regions = response.get("regions") if isinstance(response.get("regions"), list) else []
        texts = [str(r.get("text", "")) for r in regions if isinstance(r, dict)]
        matched = [truth for truth in GROUND_TRUTH if truth in texts]
        char_total = sum(len(t) for t in GROUND_TRUTH)
        char_distance = sum(min(levenshtein(t, candidate) for candidate in (texts or [""])) for t in GROUND_TRUTH)
        exact_lines = sum(1 for truth in GROUND_TRUTH if truth in texts)
        char_accuracy = round(1.0 - char_distance / max(1, char_total), 4)
        echo_ok = (
            response.get("request_id") == request_id and response.get("generation") == gen
            and response.get("expires_at_ms") == expires
        )
        success = (
            response.get("type") == "result" and status == "ok" and exact_lines == len(GROUND_TRUTH)
            and echo_ok and len(regions) <= 256
        )
        rec = {
            **req_record,
            "generation": gen, "expires_at_ms": expires,
            "sent_utc": utc_now(sent_wall), "recv_utc": utc_now(recv_wall),
            "sent_mono_ms": sent_mono, "recv_mono_ms": recv_mono,
            "client_latency_ms": client_ms,
            "worker_latency_ms": response.get("latency_ms"),
            "success": bool(success), "status": status,
            "error_code": response.get("code") if status != "ok" else None,
            "error_reason": response.get("reason") if status not in ("ok", None) else None,
            "exact_lines": exact_lines, "ground_truth_lines": len(GROUND_TRUTH),
            "char_accuracy": char_accuracy, "echo_ok": bool(echo_ok),
            "region_count": len(regions), "texts": texts,
            "memory": response.get("memory"),
            "response": response,
        }
        with requests_lock:
            requests.append(rec)
        return rec

    def asr_call(phase: str, round_no: int, order: int, timeout_s: float) -> dict[str, Any]:
        assert asr is not None and asr_ready is not None
        request_id = f"asr-{phase[:4]}-{round_no:03d}"
        req_record = make_request_record("asr", phase, round_no, order, request_id)
        request = {"op": "transcribe", "wav": str(cfg.wav), "pace": False}
        sent_wall = time.time()
        sent_mono = mono_ms()
        started = time.perf_counter()
        try:
            response = asr.request(request, timeout_s)
            client_ms = round((time.perf_counter() - started) * 1000.0, 3)
            recv_wall = time.time()
            recv_mono = mono_ms()
        except Exception as error:
            elapsed = round((time.perf_counter() - started) * 1000.0, 3)
            rec = {**req_record, "sent_utc": utc_now(sent_wall), "sent_mono_ms": sent_mono,
                   "client_latency_ms": elapsed, "success": False,
                   "status": "transport_error", "error": type(error).__name__ + ": " + str(error)[:300]}
            with requests_lock:
                requests.append(rec)
            raise
        event = response.get("event")
        finals = response.get("finals") if isinstance(response.get("finals"), list) else []
        texts = [str(f.get("text", "")) for f in finals if isinstance(f, dict)]
        joined = " ".join(texts).strip()
        normalized = normalize_speech(joined)
        success = (
            event == "transcribe_result" and len(finals) >= 1 and normalized == normalize_speech(ASR_EXPECTED)
        )
        stats = response.get("stats") if isinstance(response.get("stats"), dict) else {}
        final_lat = None
        if isinstance(stats.get("latency_ms"), dict):
            fl = stats["latency_ms"].get("final")
            if isinstance(fl, dict):
                final_lat = fl.get("last_ms")
        rec = {
            **req_record,
            "sent_utc": utc_now(sent_wall), "recv_utc": utc_now(recv_wall),
            "sent_mono_ms": sent_mono, "recv_mono_ms": recv_mono,
            "client_latency_ms": client_ms,
            "worker_wall_ms": response.get("wall_ms"),
            "asr_final_decode_ms": final_lat,
            "success": bool(success), "status": event,
            "error_code": response.get("code") if event == "error" else None,
            "final_count": len(finals), "finals": finals,
            "final_text": joined, "expected_text": ASR_EXPECTED,
            "normalized_exact": normalized == normalize_speech(ASR_EXPECTED),
            "event_counts": response.get("event_counts"),
            "response": response,
        }
        with requests_lock:
            requests.append(rec)
        return rec

    try:
        mark("baseline_start")
        set_stage("baseline")
        # start sampler before spawning any worker so the baseline is sampled too
        sampler.start()
        time.sleep(1.2)
        mark("baseline_end")
        gpu_snapshot("baseline_before_ocr")
        with state_lock:
            pass
        with samples_lock:
            base_samples = [s for s in samples if s.get("stage") == "baseline"]

        # ---- 1. start OCR worker ----
        mark("ocr_spawn")
        set_stage("ocr_loading")
        ocr_argv = cfg.ocr_argv(cfg.ocr_budget_mib)
        ocr = JsonLineWorker("ocr", ocr_argv, cwd=REPO_ROOT, env=cfg.child_env())
        ocr_spawn_mono = mono_ms()
        with procs_lock:
            procs["ocr"] = psutil.Process(ocr.pid)
        ocr_ready = ocr.wait_for(lambda m: m.get("type") == "ready", args.ready_timeout_s)
        ocr_ready_mono = mono_ms()
        mark("ocr_ready")
        set_stage("ocr_loaded_idle")
        time.sleep(args.idle_settle_s)
        gpu_snapshot("after_ocr_loaded_idle")
        mark("ocr_idle_end")

        # ---- 2. start ASR worker while OCR stays resident ----
        mark("asr_spawn")
        set_stage("asr_loading")
        asr_argv = cfg.asr_argv(cfg.asr_budget_mib)
        asr = JsonLineWorker("asr", asr_argv, cwd=AUDIO_DIR, env=cfg.child_env())
        asr_spawn_mono = mono_ms()
        with procs_lock:
            procs["asr"] = psutil.Process(asr.pid)
        asr_ready = asr.wait_for(lambda m: m.get("event") == "ready", args.ready_timeout_s)
        asr_ready_mono = mono_ms()
        mark("asr_ready")
        set_stage("asr_loaded_idle")
        time.sleep(args.idle_settle_s)
        gpu_snapshot("after_asr_loaded_idle")
        mark("asr_idle_end")

        # ---- 3. warm-up (not counted in measured latency/success) ----
        mark("warmup_start")
        set_stage("warmup")
        for w in range(max(0, args.warmup)):
            wr = ocr_call("warmup", w + 1, 1, args.request_timeout_s)
            warmups.append(wr)
            wr = asr_call("warmup", w + 1, 2, args.request_timeout_s)
            warmups.append(wr)
        if args.warmup == 0:
            pass
        mark("warmup_end")

        # ---- 4. alternating sequential phase ----
        mark("alternating_start")
        set_stage("alternating")
        for r in range(1, args.alt_rounds + 1):
            order = ("ocr", "asr") if (r % 2 == 1) else ("asr", "ocr")
            for idx, role in enumerate(order, 1):
                if role == "ocr":
                    ocr_call("alt", r, idx, args.request_timeout_s)
                else:
                    asr_call("alt", r, idx, args.request_timeout_s)
        mark("alternating_end")

        # ---- 5. concurrent paired phase ----
        mark("concurrent_start")
        set_stage("concurrent")
        for r in range(1, args.conc_rounds + 1):
            barrier = threading.Barrier(2)
            errors: list[BaseException] = []
            holders: dict[str, dict[str, Any]] = {}

            def job(role: str, round_no: int = r, bar: threading.Barrier = barrier,
                    errs: list[BaseException] = errors, hold: dict[str, dict[str, Any]] = holders) -> None:
                try:
                    bar.wait(timeout=30)
                    if role == "ocr":
                        hold["ocr"] = ocr_call("conc", round_no, 0, args.request_timeout_s)
                    else:
                        hold["asr"] = asr_call("conc", round_no, 0, args.request_timeout_s)
                except BaseException as exc:  # include in join error reporting
                    errs.append(exc)

            threads = [threading.Thread(target=job, args=("ocr",), daemon=True),
                       threading.Thread(target=job, args=("asr",), daemon=True)]
            for t in threads:
                t.start()
            for t in threads:
                t.join(timeout=args.request_timeout_s + 30)
            if any(t.is_alive() for t in threads):
                raise TimeoutError(f"concurrent round {r} did not finish")
            if errors:
                raise errors[0]
        mark("concurrent_end")

        # ---- 6. final idle snapshot, final stats, shutdown ----
        set_stage("final_idle")
        mark("final_idle_start")
        time.sleep(args.idle_settle_s)
        gpu_snapshot("final_idle")
        mark("final_idle_end")

        set_stage("shutdown")
        mark("shutdown_start")
        # ask the ASR worker for one final stats snapshot while both are still up
        try:
            asr_stats_msg = asr.request({"op": "stats"}, args.request_timeout_s)
            if isinstance(asr_stats_msg.get("stats"), dict):
                final_asr_stats = asr_stats_msg["stats"]
        except Exception as error:
            final_asr_stats = {"error": type(error).__name__ + ": " + str(error)[:200]}
        exit_codes["asr"] = asr.shutdown_asr()
        exit_codes["ocr"] = ocr.shutdown_ocr()
        mark("shutdown_end")
        time.sleep(0.5)
        gpu_snapshot("after_shutdown")
    except Exception as error:
        fatal_error = f"{type(error).__name__}: {str(error)[:800]}"
        mark("fatal_error")
    finally:
        stop.set()
        if sampler.is_alive():
            sampler.join(timeout=max(2.0, args.sampler_interval_ms / 1000.0 + 3.0))
        if ocr is not None and exit_codes.get("ocr") is None:
            exit_codes["ocr"] = ocr.kill()
        if asr is not None and exit_codes.get("asr") is None:
            exit_codes["asr"] = asr.kill()
        if asr is not None and exit_codes.get("asr") is None:
            exit_codes["asr"] = None
        # collect any remaining samples already appended
        with samples_lock:
            samples_snapshot = list(samples)
        stderr_tail = {}
        if ocr is not None:
            stderr_tail["ocr"] = ocr.stderr_tail()
        if asr is not None:
            stderr_tail["asr"] = asr.stderr_tail()
        if ocr is not None:
            exit_codes.setdefault("ocr", ocr.proc.poll())
        if asr is not None:
            exit_codes.setdefault("asr", asr.proc.poll())

    # ---------- analysis ----------
    measured = [r for r in requests if r.get("phase") in ("alt", "conc")]
    ocr_measured = [r for r in measured if r.get("worker") == "ocr"]
    asr_measured = [r for r in measured if r.get("worker") == "asr"]
    # Warmup records are kept separate but used for worker self-reported max memory.
    all_records = list(requests)

    def phase_stats(recs: list[dict[str, Any]], key: str) -> dict[str, Any]:
        return summarize([float(r[key]) for r in recs if isinstance(r.get(key), (int, float)) and r.get("success")])

    def success_block(recs: list[dict[str, Any]]) -> dict[str, Any]:
        n = len(recs)
        ok = sum(1 for r in recs if r.get("success"))
        return {"n": n, "success": ok, "success_rate": round(ok / n, 4) if n else None,
                "failures": [{"request_id": r.get("request_id"), "phase": r.get("phase"),
                              "error_code": r.get("error_code"), "status": r.get("status")}
                             for r in recs if not r.get("success")]}

    gpu_samples = [s for s in samples_snapshot if isinstance(s.get("gpu_used_mib"), (int, float))]
    stage_summary: dict[str, Any] = {}
    for stage_name in ["baseline", "ocr_loading", "ocr_loaded_idle", "asr_loading", "asr_loaded_idle",
                       "warmup", "alternating", "concurrent", "final_idle", "shutdown"]:
        rows = [s for s in samples_snapshot if s.get("stage") == stage_name and isinstance(s.get("gpu_used_mib"), (int, float))]
        if not rows:
            continue
        used = [float(s["gpu_used_mib"]) for s in rows]
        free = [float(s["gpu_free_mib"]) for s in rows if isinstance(s.get("gpu_free_mib"), (int, float))]
        util = [float(s["gpu_util_pct"]) for s in rows if isinstance(s.get("gpu_util_pct"), (int, float))]
        stage_summary[stage_name] = {
            "samples": len(rows),
            "used_mib_min": round(min(used), 1), "used_mib_median": round(percentile(used, 0.5), 1),
            "used_mib_mean": round(sum(used) / len(used), 1), "used_mib_max": round(max(used), 1),
            "free_mib_min": round(min(free), 1) if free else None,
            "util_pct_max": round(max(util), 1) if util else None,
        }
    base_rows = [s for s in gpu_samples if s.get("stage") == "baseline"]
    base_used_values = [float(s["gpu_used_mib"]) for s in base_rows]
    baseline_used_median = round(percentile(base_used_values, 0.5), 1) if base_used_values else None
    baseline_free_median = round(percentile([float(s["gpu_free_mib"]) for s in base_rows if s.get("gpu_free_mib") is not None], 0.5), 1) if base_rows else None
    peak_row = max(gpu_samples, key=lambda s: float(s["gpu_used_mib"])) if gpu_samples else None
    peak_used = round(float(peak_row["gpu_used_mib"]), 1) if peak_row else None
    peak_delta = round(peak_used - baseline_used_median, 1) if (peak_used is not None and baseline_used_median is not None) else None
    vram_target_pass = bool(peak_used is not None and peak_used <= VRAM_TARGET_MIB_BINARY)
    vram_target_pass_decimal = bool(peak_used is not None and peak_used <= VRAM_TARGET_MIB_DECIMAL)
    if peak_row:
        peak_stage = peak_row.get("stage")
        peak_utc = peak_row.get("utc")
    else:
        peak_stage = peak_utc = None

    # per-worker self-reported memory
    ocr_self: dict[str, Any] = {}
    ocr_all_resp = [r for r in all_records if r.get("worker") == "ocr" and isinstance(r.get("memory"), dict)]
    ocr_ok = [r for r in ocr_all_resp if r.get("status") == "ok"]
    if ocr_ok:
        ocr_self = {
            "budget_mib": ocr_ok[0]["memory"].get("budget_mib"),
            "max_peak_allocated_mib": round(max(float(r["memory"].get("peak_allocated_mib") or 0) for r in ocr_ok), 2),
            "max_reserved_mib": round(max(float(r["memory"].get("reserved_mib") or 0) for r in ocr_ok), 2),
            "last_allocated_mib": ocr_ok[-1]["memory"].get("allocated_mib"),
            "last_reserved_mib": ocr_ok[-1]["memory"].get("reserved_mib"),
            "last_free_mib": ocr_ok[-1]["memory"].get("free_mib"),
            "n_results": len(ocr_ok),
            "source": "worker response .memory after each inference (torch allocator, per-process)",
        }
    if ocr_ready:
        vram = ocr_ready.get("vram") if isinstance(ocr_ready.get("vram"), dict) else {}
        ocr_self["ready"] = {
            "budget_mib": vram.get("budget_mib"), "total_mib": vram.get("total_mib"),
            "free_mib_before_load": vram.get("free_mib_before_load"),
            "allocated_mib": vram.get("allocated_mib"), "reserved_mib": vram.get("reserved_mib"),
            "load_ms": ocr_ready.get("load_ms"),
            "torch_version": ocr_ready.get("torch_version"),
            "cuda_version": ocr_ready.get("cuda_version"),
            "engine_version": ocr_ready.get("engine_version"),
            "device": ocr_ready.get("device"), "device_name": ocr_ready.get("device_name"),
            "model_dir": ocr_ready.get("model_dir"),
            "models": ocr_ready.get("models"),
            "network": ocr_ready.get("network"),
        }

    asr_self: dict[str, Any] = {}
    asr_snapshots: list[dict[str, Any]] = []
    if asr_ready and isinstance(asr_ready.get("stats"), dict):
        asr_snapshots.append({"when": "ready", "stats": asr_ready["stats"]})
    if final_asr_stats:
        asr_snapshots.append({"when": "final", "stats": final_asr_stats})
    for i, r in enumerate(all_records):
        if r.get("worker") == "asr" and isinstance(r.get("response"), dict) and isinstance(r["response"].get("stats"), dict):
            asr_snapshots.append({"when": f"after_request_{r.get('request_id')}", "stats": r["response"]["stats"]})
    if asr_snapshots:
        first_stats = asr_snapshots[0]["stats"]
        last_stats = asr_snapshots[-1]["stats"] if not final_asr_stats else {"backend": final_asr_stats}
        vram_list = [s["stats"].get("vram") for s in asr_snapshots if isinstance(s["stats"].get("vram"), dict)]
        asr_self = {
            "gpu_budget_mib": first_stats.get("gpu_budget_mib"),
            "gpu_required_min_mib": first_stats.get("gpu_required_min_mib"),
            "device_policy": first_stats.get("device_policy"),
            "asr": first_stats.get("asr"), "model": first_stats.get("model"), "device": first_stats.get("device"),
            "compute_type": first_stats.get("compute_type"),
            "gpu_preflight": first_stats.get("gpu_preflight"),
            "load_ms": first_stats.get("load_ms"),
            "vram_ready": first_stats.get("vram"),
            "vram_final": (final_asr_stats or {}).get("vram") if final_asr_stats else None,
            "max_delta_peak_observed_mib_over_stats_calls": max(
                [float(v.get("delta_peak_observed_mib") or 0) for v in vram_list if v.get("delta_peak_observed_mib") is not None] or [0.0]
            ),
            "max_delta_load_mib": max([float(v.get("delta_load_mib") or 0) for v in vram_list if v.get("delta_load_mib") is not None] or [0.0]),
            "source": "worker stats() (whole-GPU nvidia-smi used delta vs its own before-load baseline; NOT isolated per-process)",
        }
    if final_asr_stats:
        asr_self["process_final"] = final_asr_stats.get("process")
        asr_self["latency_ms_final"] = final_asr_stats.get("latency_ms")

    # psutil/RSS/CPU summaries from sampler rows
    def proc_summary(role: str) -> dict[str, Any]:
        rows = [s for s in samples_snapshot if isinstance(s.get(f"{role}_rss_mib"), (int, float))]
        if not rows:
            return {"n": 0}
        rss = [float(s[f"{role}_rss_mib"]) for s in rows]
        cpus = [s for s in samples_snapshot if isinstance(s.get(f"{role}_cpu_user_s"), (int, float)) and isinstance(s.get(f"{role}_cpu_system_s"), (int, float))]
        if not cpus:
            return {"n": len(rows), "rss_mib_max": round(max(rss), 2)}
        first_cpu = cpus[0]
        last_cpu = cpus[-1]
        first_cumulative = float(first_cpu[f"{role}_cpu_user_s"]) + float(first_cpu[f"{role}_cpu_system_s"])
        last_cumulative = float(last_cpu[f"{role}_cpu_user_s"]) + float(last_cpu[f"{role}_cpu_system_s"])
        cpu_total = last_cumulative - first_cumulative  # window delta last minus first sample
        wall_s = (float(last_cpu["mono_ms"]) - float(first_cpu["mono_ms"])) / 1000.0
        # stage slices
        by_stage: dict[str, Any] = {}
        for st in ("warmup", "alternating", "concurrent", "final_idle"):
            srows = [s for s in cpus if s.get("stage") == st]
            if len(srows) >= 2:
                a, b = srows[0], srows[-1]
                dcpu = (float(b[f"{role}_cpu_user_s"]) + float(b[f"{role}_cpu_system_s"])) - (float(a[f"{role}_cpu_user_s"]) + float(a[f"{role}_cpu_system_s"]))
                dwall = (float(b["mono_ms"]) - float(a["mono_ms"])) / 1000.0
                by_stage[st] = {
                    "cpu_s_delta": round(dcpu, 3), "wall_s": round(dwall, 3),
                    "avg_cpu_pct_of_one_core": round(dcpu / dwall * 100.0, 1) if dwall > 0 else None,
                    "rss_mib_max": round(max(float(s[f"{role}_rss_mib"]) for s in srows), 2),
                }
        # idle-after-load RSS value: median in asr_loaded_idle stage after both loaded
        idle_rows = [s for s in rows if s.get("stage") == "asr_loaded_idle"]
        pid_rows = [s for s in rows if s.get(f"{role}_pid") is not None]
        all_pids = sorted({int(pid) for s in rows for pid in (s.get(f"{role}_pids") or [])})
        return {
            "n": len(rows),
            "root_pid": int(pid_rows[0][f"{role}_pid"]) if pid_rows else None,
            "all_pids_seen": all_pids,
            "max_process_count_in_tree": max(int(s.get(f"{role}_process_count") or 1) for s in rows),
            "rss_mib_first": round(rss[0], 2), "rss_mib_max": round(max(rss), 2),
            "rss_mib_last": round(rss[-1], 2),
            "rss_mib_after_both_loaded_idle_median": round(percentile([float(s[f"{role}_rss_mib"]) for s in idle_rows], 0.5), 2) if idle_rows else None,
            "cpu_user_s_last_sample": round(float(last_cpu[f"{role}_cpu_user_s"]), 3),
            "cpu_system_s_last_sample": round(float(last_cpu[f"{role}_cpu_system_s"]), 3),
            "cpu_total_s_first_sample_cumulative": round(first_cumulative, 3),
            "cpu_total_s_last_sample_cumulative": round(last_cumulative, 3),
            "cpu_total_s_over_sample_window": round(cpu_total, 3),
            "cpu_total_definition": "over_sample_window = last_sample_cumulative - first_sample_cumulative; avg_cpu_pct uses this window delta. last_sample_cumulative is cumulative since process creation at the last psutil sample (first sample can be non-zero, e.g. ASR 0.125 s).",
            "sample_window_s": round(wall_s, 3),
            "avg_cpu_pct_of_one_core_over_window": round(cpu_total / wall_s * 100.0, 1) if wall_s > 0 else None,
            "max_num_threads": max(int(s.get(f"{role}_num_threads") or 0) for s in rows),
            "by_stage": by_stage,
            "source": "external psutil sampler on the worker PID (includes startup/model load + all inference); RSS includes interpreter + model",
        }

    concurrency = []
    by_round_conc: dict[int, dict[str, dict[str, Any]]] = {}
    for r in measured:
        if r.get("phase") == "conc" and isinstance(r.get("round"), int):
            by_round_conc.setdefault(r["round"], {})[r.get("worker", "")] = r
    for round_no, pair in sorted(by_round_conc.items()):
        if "ocr" in pair and "asr" in pair:
            o, a = pair["ocr"], pair["asr"]
            overlap = max(0.0, min(float(o["recv_mono_ms"]), float(a["recv_mono_ms"])) - max(float(o["sent_mono_ms"]), float(a["sent_mono_ms"])))
            concurrency.append({"round": round_no, "overlap_ms": round(overlap, 3),
                                "ocr_client_ms": o["client_latency_ms"], "asr_client_ms": a["client_latency_ms"],
                                "pair_wall_ms": round(max(float(o["recv_mono_ms"]), float(a["recv_mono_ms"])) - min(float(o["sent_mono_ms"]), float(a["sent_mono_ms"])), 3)})
    overlaps = [c["overlap_ms"] for c in concurrency]
    concurrency_summary = {
        "paired_rounds": len(concurrency),
        "rounds_with_overlap_gt_0": sum(1 for v in overlaps if v > 0),
        "overlap_ms_min": round(min(overlaps), 3) if overlaps else None,
        "overlap_ms_p50": round(percentile(overlaps, 0.5), 3) if overlaps else None,
        "overlap_ms_max": round(max(overlaps), 3) if overlaps else None,
        "pair_wall_ms_p50": round(percentile([c["pair_wall_ms"] for c in concurrency], 0.5), 3) if concurrency else None,
        "pair_wall_ms_p95": round(percentile([c["pair_wall_ms"] for c in concurrency], 0.95), 3) if concurrency else None,
    }

    summary = {
        "generated_at_utc": utc_now(),
        "rounds": {
            "alt_rounds": args.alt_rounds, "concurrent_rounds": args.conc_rounds,
            "warmup_rounds": args.warmup, "total_paired_rounds": args.alt_rounds + args.conc_rounds,
            "ocr_measured_requests": len(ocr_measured), "asr_measured_requests": len(asr_measured),
        },
        "latency_ms": {
            "ocr": {
                "overall": success_block(ocr_measured) | {"client_latency": phase_stats(ocr_measured, "client_latency_ms"),
                                                          "worker_inference_latency": phase_stats(ocr_measured, "worker_latency_ms")},
                "alternating": success_block([r for r in ocr_measured if r.get("phase") == "alt"]) | {"client_latency": phase_stats([r for r in ocr_measured if r.get("phase") == "alt"], "client_latency_ms"), "worker_inference_latency": phase_stats([r for r in ocr_measured if r.get("phase") == "alt"], "worker_latency_ms")},
                "concurrent": success_block([r for r in ocr_measured if r.get("phase") == "conc"]) | {"client_latency": phase_stats([r for r in ocr_measured if r.get("phase") == "conc"], "client_latency_ms"), "worker_inference_latency": phase_stats([r for r in ocr_measured if r.get("phase") == "conc"], "worker_latency_ms")},
            },
            "asr": {
                "overall": success_block(asr_measured) | {"client_latency": phase_stats(asr_measured, "client_latency_ms"), "worker_wall": phase_stats(asr_measured, "worker_wall_ms"), "final_decode": phase_stats(asr_measured, "asr_final_decode_ms")},
                "alternating": success_block([r for r in asr_measured if r.get("phase") == "alt"]) | {"client_latency": phase_stats([r for r in asr_measured if r.get("phase") == "alt"], "client_latency_ms"), "worker_wall": phase_stats([r for r in asr_measured if r.get("phase") == "alt"], "worker_wall_ms"), "final_decode": phase_stats([r for r in asr_measured if r.get("phase") == "alt"], "asr_final_decode_ms")},
                "concurrent": success_block([r for r in asr_measured if r.get("phase") == "conc"]) | {"client_latency": phase_stats([r for r in asr_measured if r.get("phase") == "conc"], "client_latency_ms"), "worker_wall": phase_stats([r for r in asr_measured if r.get("phase") == "conc"], "worker_wall_ms"), "final_decode": phase_stats([r for r in asr_measured if r.get("phase") == "conc"], "asr_final_decode_ms")},
            },
        },
        "warmup": {
            "records": len(warmups),
            "ocr_client_ms": [r.get("client_latency_ms") for r in warmups if r.get("worker") == "ocr"],
            "asr_client_ms": [r.get("client_latency_ms") for r in warmups if r.get("worker") == "asr"],
            "ocr_success": [r.get("success") for r in warmups if r.get("worker") == "ocr"],
            "asr_success": [r.get("success") for r in warmups if r.get("worker") == "asr"],
        },
        "vram": {
            "target_gib": VRAM_TARGET_GIB,
            "target_mib_binary_5p5GiB": VRAM_TARGET_MIB_BINARY,
            "target_mib_decimal_5p5GB": VRAM_TARGET_MIB_DECIMAL,
            "baseline_used_mib_median": baseline_used_median,
            "baseline_free_mib_median": baseline_free_median,
            "whole_gpu_used_peak_mib": peak_used,
            "whole_gpu_used_peak_stage": peak_stage,
            "whole_gpu_used_peak_utc": peak_utc,
            "peak_delta_vs_baseline_mib": peak_delta,
            "whole_gpu_used_peak_gib": round(peak_used / 1024.0, 3) if peak_used is not None else None,
            "whole_gpu_free_min_mib": round(min(float(s["gpu_free_mib"]) for s in gpu_samples if s.get("gpu_free_mib") is not None), 1) if gpu_samples else None,
            "vram_target_pass_binary_5p5GiB": vram_target_pass,
            "vram_target_pass_decimal_5p5GB": vram_target_pass_decimal,
            "stage_summary": stage_summary,
            "direct_gpu_snapshots": snapshots,
            "sample_count": len(gpu_samples),
            "sampler_interval_ms_target": args.sampler_interval_ms,
            "measurement": "whole-GPU nvidia-smi memory.used/free from a sampler thread plus stage snapshots; shared machine has non-benchmark GPU clients, so used includes them and delta is a coarse signal",
            "gpu_free_field_definition": "gpu_free_mib is the raw nvidia-smi memory.free field (not total-used); nvidia-smi memory.used+memory.free can be below total due to reserved/unreported MiB. Upstream ASR stats' vram.free_mib is derived as total_mib - system_used_mib and is a different number; never mix them. Target checks use memory.used only.",
            "peak_definition": "whole_gpu_used_peak_mib is the maximum observed on the sampler grid (~sampler_interval_ms_target; actual start spacing can be longer due to query overhead). Sub-interval spikes cannot be excluded; this is an observed peak, not an exact instantaneous maximum.",
            "sampling_alignment": "Each sample records mono_ms and stage before nvidia-smi is invoked; utc and psutil fields are read after it returns. Boundary rows may carry the previous stage label while including a just-spawned process. Newer evidence rows also record stage_at_query_end, gpu_query_done_mono_ms and gpu_query_latency_ms; stage_summary groups by the pre-query label for comparability with the original canonical evidence.",
        },
        "worker_self_report": {"ocr": ocr_self, "asr": asr_self},
        "process": {"psutil_sampler": {"ocr": proc_summary("ocr"), "asr": proc_summary("asr")}},
        "concurrency": concurrency_summary,
        "worker_exit_codes": exit_codes,
    }

    evidence = {
        "evidence": "local_combo_co_residency",
        "schema": "hyperreactor.local_combo.co_residency/1",
        "generated_at_utc": utc_now(),
        "harness": {"path": "tools/local_combo/combo_bench.py", "version": 1, "argv_display": cfg.argv_display(sys.argv)},
        "host": {
            "platform": platform.platform(), "machine": platform.machine(),
            "python": sys.version.split()[0], "cpu_count": os.cpu_count(),
        },
        "config": {
            "paths_display": cfg.display(),
            "env_requirements": ["HR_LOCAL_AUDIO_CACHE", "HR_AUDIO_CUDA_LIBS_DIR", "optional HR_LOCAL_OCR_MODEL_DIR/HR_OCR_PYTHON/HR_AUDIO_PYTHON"],
            "ocr_budget_mib": cfg.ocr_budget_mib, "asr_budget_mib": cfg.asr_budget_mib,
            "asr_transport": cfg.asr_transport,
            "alt_rounds": args.alt_rounds, "concurrent_rounds": args.conc_rounds, "warmup": args.warmup,
            "sampler_interval_ms_target": args.sampler_interval_ms,
            "request_timeout_s": args.request_timeout_s, "ready_timeout_s": args.ready_timeout_s,
            "target_gib": VRAM_TARGET_GIB,
        },
        "inputs": inputs,
        "worker_bootstrap": {
            "ocr": {
                "argv_display": cfg.argv_display(ocr_argv), "spawn_mono_ms": ocr_spawn_mono,
                "ready_mono_ms": ocr_ready_mono, "load_ms_startup_to_ready": round(ocr_ready_mono - ocr_spawn_mono, 1) if (ocr_ready_mono is not None and ocr_spawn_mono is not None) else None,
                "ready": ocr_ready,
            },
            "asr": {
                "argv_display": cfg.argv_display(asr_argv), "spawn_mono_ms": asr_spawn_mono,
                "ready_mono_ms": asr_ready_mono, "load_ms_startup_to_ready": round(asr_ready_mono - asr_spawn_mono, 1) if (asr_ready_mono is not None and asr_spawn_mono is not None) else None,
                "ready": asr_ready,
            },
        },
        "markers": markers,
        "warmups": warmups,
        "requests": requests,
        "samples": samples_snapshot,
        "final": {
            "asr_final_stats": final_asr_stats,
            "worker_exit_codes": exit_codes,
            "worker_stderr_nonjson_tail": stderr_tail,
            "ocr_non_json_stdout": ocr.non_json_stdout[-20:] if ocr is not None else [],
            "asr_non_json_stdout": asr.non_json_stdout[-20:] if asr is not None else [],
            "fatal_error": fatal_error,
        },
        "summary": summary,
    }
    scrubbed = cfg.scrub_obj(evidence)
    text = json.dumps(scrubbed, ensure_ascii=False, indent=1) + "\n"
    # hard guard: never commit a home directory or Windows user profile path
    home_text = str(Path.home())
    assert home_text not in text, "home directory leaked into evidence"
    assert re.search(r"[A-Za-z]:\\Users\\[^\\\s\"]+", text) is None, "Windows user profile path leaked into evidence"
    json_path = out_dir / f"{prefix}.json"
    json_path.write_text(text, encoding="utf-8")

    # requests CSV
    csv_path = out_dir / f"requests-{cfg.tag}.csv"
    fieldnames = [
        "phase", "round", "worker", "order_in_round", "request_id", "success",
        "client_latency_ms", "worker_latency_ms", "worker_wall_ms", "asr_final_decode_ms",
        "status", "error_code", "sent_utc", "recv_utc", "sent_mono_ms", "recv_mono_ms",
        "exact_lines", "char_accuracy", "region_count", "final_count", "final_text",
        "ocr_peak_allocated_mib", "ocr_reserved_mib", "ocr_allocated_mib",
    ]
    with open(csv_path, "w", newline="", encoding="utf-8") as fh:
        writer = csv.DictWriter(fh, fieldnames=fieldnames, extrasaction="ignore")
        writer.writeheader()
        for r in requests:
            if r.get("worker") == "ocr":
                mem = r.get("memory") or {}
                writer.writerow({
                    **{k: r.get(k) for k in fieldnames},
                    "ocr_peak_allocated_mib": mem.get("peak_allocated_mib"),
                    "ocr_reserved_mib": mem.get("reserved_mib"),
                    "ocr_allocated_mib": mem.get("allocated_mib"),
                })
            else:
                writer.writerow({**{k: r.get(k) for k in fieldnames},
                                 "worker_wall_ms": r.get("worker_wall_ms"),
                                 "asr_final_decode_ms": r.get("asr_final_decode_ms"),
                                 "final_text": r.get("final_text")})
    # samples CSV
    samples_csv = out_dir / f"samples-{cfg.tag}.csv"
    sample_fields = ["utc", "mono_ms", "stage", "gpu_used_mib", "gpu_free_mib", "gpu_util_pct", "gpu_total_mib",
                     "ocr_pid", "ocr_rss_mib", "ocr_cpu_user_s", "ocr_cpu_system_s", "ocr_num_threads",
                     "asr_pid", "asr_rss_mib", "asr_cpu_user_s", "asr_cpu_system_s", "asr_num_threads",
                     "utc_capture_lag_ms", "stage_at_query_end", "gpu_query_done_mono_ms", "gpu_query_latency_ms"]
    with open(samples_csv, "w", newline="", encoding="utf-8") as fh:
        writer = csv.DictWriter(fh, fieldnames=sample_fields, extrasaction="ignore")
        writer.writeheader()
        for s in samples_snapshot:
            writer.writerow(s)
    def out_label(path: Path) -> str:
        try:
            return str(path.relative_to(REPO_ROOT))
        except ValueError:
            return "<OUT_DIR>/" + path.name
    print(json.dumps({"ok": fatal_error is None, "evidence": out_label(json_path),
                      "requests_csv": out_label(csv_path),
                      "samples_csv": out_label(samples_csv),
                      "fatal_error": fatal_error,
                      "summary": {
                          "rounds": summary["rounds"], "vram": {k: summary["vram"][k] for k in ["baseline_used_mib_median", "whole_gpu_used_peak_mib", "peak_delta_vs_baseline_mib", "vram_target_pass_binary_5p5GiB", "vram_target_pass_decimal_5p5GB"]},
                          "latency_ms": {w: {"overall_client": summary["latency_ms"][w]["overall"]["client_latency"], "success_rate": summary["latency_ms"][w]["overall"]["success_rate"]} for w in ("ocr", "asr")},
                          "concurrency": summary["concurrency"],
                      }}, ensure_ascii=False, indent=1))
    return 0 if fatal_error is None else 1


def run_refusals(args: argparse.Namespace) -> int:
    cfg = Config(args)
    cases_spec: list[dict[str, Any]] = [
        {
            "case": "asr_gpu_budget_64mib", "role": "asr", "budget_mib": 64,
            "argv": cfg.asr_upstream_argv(64), "cwd": AUDIO_DIR, "env_extra": {},
            "expected_codes": ["budget_below_required"], "expected_exit_codes": [4],
            "why": "declared ASR GPU budget below conservative tiny requirement (512 MiB)",
        },
        {
            "case": "asr_gpu_budget_omitted", "role": "asr", "budget_mib": None,
            "argv": cfg.asr_upstream_argv(None), "cwd": AUDIO_DIR, "env_extra": {},
            "expected_codes": ["gpu_budget_required"], "expected_exit_codes": [4],
            "why": "device=cuda without an explicit positive GPU budget",
        },
        {
            "case": "asr_hidden_cuda", "role": "asr", "budget_mib": cfg.asr_budget_mib,
            "argv": cfg.asr_upstream_argv(cfg.asr_budget_mib), "cwd": AUDIO_DIR, "env_extra": {"CUDA_VISIBLE_DEVICES": "-1"},
            "expected_codes": ["cuda_unavailable", "cuda_runtime_unavailable"], "expected_exit_codes": [4],
            "why": "CUDA hidden from the process: CUDA request must fail typed, never continue on CPU",
        },
        {
            "case": "ocr_vram_budget_64mib", "role": "ocr", "budget_mib": 64,
            "argv": cfg.ocr_argv(64), "cwd": REPO_ROOT, "env_extra": {},
            "expected_codes": ["cuda_oom"], "expected_exit_codes": [6],
            "why": "real EasyOCR model load under a 64 MiB per-process CUDA allocator cap",
        },
        {
            "case": "ocr_vram_budget_100000mib", "role": "ocr", "budget_mib": 100000,
            "argv": cfg.ocr_argv(100000), "cwd": REPO_ROOT, "env_extra": {},
            "expected_codes": ["vram_insufficient"], "expected_exit_codes": [3],
            "why": "declared OCR budget above total/free GPU memory: preflight refusal before model load",
        },
        {
            "case": "ocr_hidden_cuda", "role": "ocr", "budget_mib": cfg.ocr_budget_mib,
            "argv": cfg.ocr_argv(cfg.ocr_budget_mib), "cwd": REPO_ROOT, "env_extra": {"CUDA_VISIBLE_DEVICES": "-1"},
            "expected_codes": ["cuda_unavailable"], "expected_exit_codes": [2],
            "why": "CUDA hidden from torch: CUDA-only worker must refuse, not run EasyOCR on CPU",
        },
    ]
    results = []
    for spec in cases_spec:
        env = cfg.child_env(spec["env_extra"])
        before = gpu_query()
        started_utc = utc_now()
        started = time.perf_counter()
        timed_out = False
        out = err = ""
        code: int | None = None
        try:
            proc = subprocess.Popen(
                spec["argv"], cwd=str(spec["cwd"]), env=env,
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                text=True, encoding="utf-8", errors="replace", creationflags=CREATE_NO_WINDOW,
            )
            try:
                out, err = proc.communicate(input="", timeout=args.timeout_s)
                code = proc.returncode
            except subprocess.TimeoutExpired:
                timed_out = True
                proc.kill()
                out, err = proc.communicate()
                code = proc.returncode
        except Exception as error:  # noqa: BLE001
            err = f"{type(error).__name__}: {str(error)[:500]}"
        elapsed_ms = round((time.perf_counter() - started) * 1000.0, 1)
        time.sleep(0.4)
        after = gpu_query()
        responses: list[Any] = []
        nonjson: list[str] = []
        for line in (out or "").splitlines():
            stripped = line.strip()
            if not stripped:
                continue
            try:
                responses.append(json.loads(stripped))
            except json.JSONDecodeError:
                nonjson.append(stripped[:1000])
        error_codes: list[str] = []
        ready_seen = False
        success_seen = False
        for response in responses:
            if not isinstance(response, dict):
                continue
            if response.get("type") == "ready" or response.get("event") == "ready":
                ready_seen = True
            if response.get("status") == "ok" or response.get("event") == "transcribe_result":
                success_seen = True
            if "code" in response and response["code"]:
                error_codes.append(str(response["code"]))
            if response.get("event") == "error" and response.get("error") == "asr_error":
                # error object is {"event":"error","error":"asr_error","code":...,"details":...}
                pass
        code_observed = error_codes[0] if error_codes else None
        typed_refusal = bool(code is not None and code != 0 and error_codes)
        passed = bool(
            typed_refusal and not timed_out and not ready_seen and not success_seen
            and code_observed in spec["expected_codes"] and code in spec["expected_exit_codes"]
        )
        # cpu fallback evidence: a ready event or a successful result would show it did not
        # fail closed; the typed error code/message and non-zero exit are the refusal signal.
        result = {
            "case": spec["case"], "role": spec["role"], "budget_mib": spec["budget_mib"],
            "why": spec["why"],
            "argv_display": cfg.argv_display(spec["argv"]),
            "env_extra": spec["env_extra"], "cwd_display": cfg.scrub(str(spec["cwd"])),
            "started_utc": started_utc, "elapsed_ms": elapsed_ms,
            "exit_code": code, "expected_exit_codes": spec["expected_exit_codes"],
            "expected_codes": spec["expected_codes"], "observed_error_codes": error_codes,
            "typed_refusal": typed_refusal, "ready_seen": ready_seen, "success_result_seen": success_seen,
            "cpu_fallback_observed": bool(success_seen or ready_seen),
            "timed_out": timed_out,
            "pass": passed,
            "responses": responses,
            "non_json_stdout": nonjson,
            "stderr_tail": (err or "").splitlines()[-30:],
            "gpu_before": before, "gpu_after": after,
        }
        results.append(result)
        print(f"[refusal] {spec['case']}: exit={code} code={code_observed} passed={passed} elapsed={elapsed_ms}ms", flush=True)
    summary = {
        "generated_at_utc": utc_now(),
        "cases_total": len(results), "cases_passed": sum(1 for r in results if r["pass"]),
        "all_passed": all(r["pass"] for r in results),
        "cpu_fallback_observed_in_any_case": any(r["cpu_fallback_observed"] for r in results),
        "any_ready_emitted": any(r["ready_seen"] for r in results),
        "any_success_result_emitted": any(r["success_result_seen"] for r in results),
        "note": "All cases are real worker process launches with stdin closed after start; a refused start emits a typed error JSON and exits non-zero. No CPU retry or fallback run was observed.",
    }
    evidence = {
        "evidence": "local_combo_gpu_budget_refusals",
        "schema": "hyperreactor.local_combo.refusals/1",
        "generated_at_utc": utc_now(),
        "host": {"platform": platform.platform(), "python": sys.version.split()[0]},
        "config_display": cfg.display(),
        "cases": results, "summary": summary,
    }
    out_dir = cfg.out_dir
    out_dir.mkdir(parents=True, exist_ok=True)
    path = out_dir / f"refusals-{cfg.tag}.json"
    text = json.dumps(cfg.scrub_obj(evidence), ensure_ascii=False, indent=1) + "\n"
    assert str(Path.home()) not in text, "home directory leaked into refusals evidence"
    assert re.search(r"[A-Za-z]:\\Users\\[^\\\s\"]+", text) is None, "Windows user profile path leaked"
    path.write_text(text, encoding="utf-8")
    try:
        path_label = str(path.relative_to(REPO_ROOT))
    except ValueError:
        path_label = "<OUT_DIR>/" + path.name
    print(json.dumps({"ok": summary["all_passed"], "refusals": path_label, "summary": summary}, ensure_ascii=False))
    return 0 if summary["all_passed"] else 1


def add_common_args(parser: argparse.ArgumentParser) -> None:
    parser.add_argument("--audio-cache-dir", default=None, help="audio cache root (default env HR_LOCAL_AUDIO_CACHE)")
    parser.add_argument("--cuda-libs-dir", default=None, help="CUDA 12 DLL directory (default env HR_AUDIO_CUDA_LIBS_DIR)")
    parser.add_argument("--ocr-model-dir", default=None, help="EasyOCR model dir (default env HR_LOCAL_OCR_MODEL_DIR or ~/.EasyOCR/model)")
    parser.add_argument("--ocr-python", default=None, help="Python executable for OCR worker (default env HR_OCR_PYTHON or 'python')")
    parser.add_argument("--audio-python", default=None, help="venv Python executable for audio worker (default <cache>/venv/.../python)")
    parser.add_argument("--wav", default=None, help="synthetic WAV input (default <cache>/audio/sapi-en-open-settings.wav)")
    parser.add_argument("--ocr-budget-mib", type=int, default=1024)
    parser.add_argument("--asr-budget-mib", type=int, default=3072)
    parser.add_argument("--out-dir", default=str(DEFAULT_OUT_DIR))
    parser.add_argument("--tag", default=DEFAULT_TAG)
    parser.add_argument("--asr-transport", choices=["upstream", "driver"], default="upstream",
                        help="ASR worker for residency: 'upstream' = fixed serve-jsonl (default after merge 178e43d9); 'driver' = pre-fix additive driver used for the original canonical run")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    p_res = sub.add_parser("residency", help="run the real two-worker co-residency measurement")
    add_common_args(p_res)
    p_res.add_argument("--alt-rounds", type=int, default=20)
    p_res.add_argument("--conc-rounds", type=int, default=30)
    p_res.add_argument("--warmup", type=int, default=1)
    p_res.add_argument("--sampler-interval-ms", type=float, default=200.0)
    p_res.add_argument("--request-timeout-s", type=float, default=180.0)
    p_res.add_argument("--ready-timeout-s", type=float, default=180.0)
    p_res.add_argument("--idle-settle-s", type=float, default=1.2)
    p_res.set_defaults(func=run_residency)
    p_ref = sub.add_parser("refusals", help="run real GPU-budget and CUDA-hidden refusal cases")
    add_common_args(p_ref)
    p_ref.add_argument("--timeout-s", type=float, default=180.0)
    p_ref.set_defaults(func=run_refusals)
    args = parser.parse_args()
    return int(args.func(args))


if __name__ == "__main__":
    raise SystemExit(main())
