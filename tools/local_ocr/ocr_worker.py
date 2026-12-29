#!/usr/bin/env python3
"""Local OCR operator worker: EasyOCR on CUDA only, newline-delimited JSON on stdio.

Design rules (see docs/LOCAL-OCR.md):
* CUDA is mandatory. If torch.cuda is unavailable the worker emits cuda_unavailable
  and exits; it never lets EasyOCR silently fall back to CPU.
* A per-process VRAM budget is set with torch.cuda.set_per_process_memory_fraction.
  Before loading, free VRAM must be at least the configured budget. A budget overrun or
  CUDA out-of-memory is an explicit refusal (status refused, code cuda_oom /
  vram_budget_exceeded); there is no retry on CPU and no silent truncation.
* The protocol carries one changed-region frame (RGBA8, base64) plus generation and
  expires_at_ms. Results echo exactly that generation/expires_at_ms and contain only
  text, bbox, confidence and numeric resource/timing metadata. Expired requests never
  run, and results completed at/after expires_at_ms are discarded.
* The worker only reads stdin and writes stdout. It opens no sockets, reads no files
  other than the cached model files, and never logs frame pixels or credentials.
"""
from __future__ import annotations

import argparse
import base64
import json
import math
import os
import platform
import sys
import time
from datetime import datetime, timezone
from typing import Any

PROTOCOL = 1
MIB = 1024.0 * 1024.0

EXIT_OK = 0
EXIT_BAD_ARGS = 1
EXIT_CUDA_UNAVAILABLE = 2
EXIT_VRAM_INSUFFICIENT = 3
EXIT_MODEL = 4
EXIT_VRAM_BUDGET_EXCEEDED = 5
EXIT_CUDA_OOM = 6
EXIT_INTERNAL = 7

MAX_TEXT_CHARS = 2048
MAX_REGIONS = 256
MAX_DIM = 4096


def now_ms() -> int:
    return int(time.time() * 1000)


def emit(obj: dict) -> None:
    sys.stdout.write(json.dumps(obj, ensure_ascii=False, separators=(",", ":")) + "\n")
    sys.stdout.flush()


def short_error(exc: BaseException, limit: int = 400) -> str:
    text = str(exc).replace("\r", " ").replace("\n", " ").strip()
    return text[:limit]


def display_model_dir(path: str) -> str:
    home = os.path.expanduser("~")
    try:
        rel = os.path.relpath(path, home)
    except Exception:
        return "<custom-model-dir>"
    if not rel.startswith("..") and not os.path.isabs(rel):
        return "~/" + rel.replace(os.sep, "/")
    return "<custom-model-dir>"


class StartupRefusal(Exception):
    def __init__(self, code: str, message: str, exit_code: int, **details: Any):
        super().__init__(message)
        self.code = code
        self.message = message
        self.exit_code = exit_code
        self.details = details


class RequestRefusal(Exception):
    def __init__(self, code: str, message: str, exit_after: bool = False):
        super().__init__(message)
        self.code = code
        self.message = message
        self.exit_after = exit_after


def required_model_files(languages: list[str]) -> list[str]:
    files = ["craft_mlt_25k.pth"]
    if any(lang in ("ch_sim", "ch_tra") for lang in languages):
        files.append("zh_sim_g2.pth")
    elif "en" in languages:
        files.append("english_g2.pth")
    else:
        raise StartupRefusal(
            "unsupported_languages",
            "this worker ships cached models for ch_sim/ch_tra/en only",
            EXIT_MODEL,
        )
    return files


class OcrSession:
    """One CUDA-only EasyOCR session with an explicit VRAM budget."""

    def __init__(self, args: argparse.Namespace):
        self.args = args
        self.languages = [x.strip() for x in args.languages.split(",") if x.strip()]
        self.budget_mib = int(args.vram_budget_mib)
        self.budget_bytes = self.budget_mib * 1024 * 1024
        self.max_frame_bytes = int(args.max_frame_bytes)
        self.model_dir = os.path.expanduser(args.model_dir)
        self.model_dir_display = display_model_dir(self.model_dir)
        self.device_index = int(args.device_index)
        self.min_confidence = float(args.min_confidence)
        self._load()

    def _cuda_memory(self) -> dict:
        torch = self.torch
        idx = self.device_index
        torch.cuda.synchronize(idx)
        free, total = torch.cuda.mem_get_info(idx)
        return {
            "budget_mib": self.budget_mib,
            "allocated_mib": round(torch.cuda.memory_allocated(idx) / MIB, 2),
            "reserved_mib": round(torch.cuda.memory_reserved(idx) / MIB, 2),
            "peak_allocated_mib": round(torch.cuda.max_memory_allocated(idx) / MIB, 2),
            "free_mib": round(free / MIB, 2),
            "total_mib": round(total / MIB, 2),
        }

    def _load(self) -> None:
        try:
            import torch
        except Exception as exc:
            raise StartupRefusal("torch_unavailable", short_error(exc), EXIT_CUDA_UNAVAILABLE)
        self.torch = torch
        if not bool(torch.cuda.is_available()):
            raise StartupRefusal(
                "cuda_unavailable",
                "torch.cuda.is_available() is false; CPU OCR fallback is not permitted",
                EXIT_CUDA_UNAVAILABLE,
            )
        idx = self.device_index
        try:
            torch.cuda.set_device(idx)
            self.device_name = torch.cuda.get_device_name(idx)
            free, total = torch.cuda.mem_get_info(idx)
        except Exception as exc:
            raise StartupRefusal("cuda_unavailable", short_error(exc), EXIT_CUDA_UNAVAILABLE)
        self.total_bytes = int(total)
        self.free_bytes_before = int(free)
        self.free_mib_before = round(free / MIB, 2)
        self.total_mib = round(total / MIB, 2)
        if free < self.budget_bytes:
            raise StartupRefusal(
                "vram_insufficient",
                f"free VRAM {free / MIB:.1f} MiB is below the declared budget {self.budget_mib} MiB",
                EXIT_VRAM_INSUFFICIENT,
                budget_mib=self.budget_mib, free_mib=self.free_mib_before, total_mib=self.total_mib,
            )
        try:
            self.model_files = required_model_files(self.languages)
        except StartupRefusal:
            raise
        missing = [name for name in self.model_files if not os.path.isfile(os.path.join(self.model_dir, name))]
        if missing:
            raise StartupRefusal(
                "model_missing",
                "required cached model files are missing: " + ", ".join(missing) + " (downloads are disabled)",
                EXIT_MODEL,
                missing=missing,
            )
        # Hard per-process cap enforced by the CUDA caching allocator.
        torch.cuda.set_per_process_memory_fraction(self.budget_bytes / self.total_bytes, idx)
        try:
            import easyocr
        except Exception as exc:
            raise StartupRefusal("easyocr_unavailable", short_error(exc), EXIT_MODEL)
        self.easyocr = easyocr
        load_started = time.perf_counter()
        try:
            reader = easyocr.Reader(
                self.languages,
                gpu=True,
                model_storage_directory=self.model_dir,
                download_enabled=False,
                verbose=False,
                quantize=True,
            )
        except torch.cuda.OutOfMemoryError as exc:
            raise StartupRefusal(
                "cuda_oom", short_error(exc), EXIT_CUDA_OOM, budget_mib=self.budget_mib, phase="model_load",
            )
        except FileNotFoundError as exc:
            raise StartupRefusal("model_missing", short_error(exc), EXIT_MODEL)
        except Exception as exc:
            raise StartupRefusal(
                "model_load_failed", f"{type(exc).__name__}: {short_error(exc)}", EXIT_MODEL,
                budget_mib=self.budget_mib, phase="model_load",
            )
        self.load_ms = round((time.perf_counter() - load_started) * 1000.0, 2)
        if getattr(reader, "device", None) != "cuda":
            raise StartupRefusal(
                "cpu_fallback_refused",
                f"EasyOCR returned device {getattr(reader, 'device', None)!r}; refusing CPU execution",
                EXIT_INTERNAL,
            )
        for label, net in (("detector", reader.detector), ("recognizer", reader.recognizer)):
            try:
                devices = {str(p.device.type) for p in net.parameters()}
            except Exception as exc:
                raise StartupRefusal("cpu_fallback_refused", f"cannot inspect {label} parameters: {short_error(exc)}", EXIT_INTERNAL)
            if devices != {"cuda"}:
                raise StartupRefusal(
                    "cpu_fallback_refused",
                    f"{label} parameters are on {sorted(devices)}, not CUDA",
                    EXIT_INTERNAL,
                )
        self.reader = reader
        after_load = self._cuda_memory()
        if max(after_load["allocated_mib"], after_load["reserved_mib"], after_load["peak_allocated_mib"]) > self.budget_mib + 0.05:
            raise StartupRefusal(
                "vram_budget_exceeded",
                f"model load used {after_load} above budget {self.budget_mib} MiB",
                EXIT_VRAM_BUDGET_EXCEEDED,
                budget_mib=self.budget_mib, observed_mib=max(after_load["peak_allocated_mib"], after_load["reserved_mib"]),
            )
        self.after_load_memory = after_load

    def ready_info(self) -> dict:
        return {
            "type": "ready",
            "protocol": PROTOCOL,
            "engine": "easyocr",
            "engine_version": getattr(self.easyocr, "__version__", "unknown"),
            "torch_version": self.torch.__version__,
            "cuda_version": self.torch.version.cuda,
            "device": f"cuda:{self.device_index}",
            "device_name": self.device_name,
            "languages": self.languages,
            "vram": {
                "budget_mib": self.budget_mib,
                "total_mib": self.total_mib,
                "free_mib_before_load": self.free_mib_before,
                "allocated_mib": self.after_load_memory["allocated_mib"],
                "reserved_mib": self.after_load_memory["reserved_mib"],
            },
            "models": {"detector": self.model_files[0], "recognizer": self.model_files[-1], "quantize": True},
            "model_dir": self.model_dir_display,
            "load_ms": self.load_ms,
            "network": "offline_downloads_disabled",
        }

    def recognize_raw(self, raw: bytes, width: int, height: int) -> tuple[list[dict], float, dict]:
        import numpy as np
        torch = self.torch
        idx = self.device_index
        image = np.frombuffer(raw, dtype=np.uint8).reshape(height, width, 4)
        torch.cuda.synchronize(idx)
        torch.cuda.reset_peak_memory_stats(idx)
        started = time.perf_counter()
        try:
            found = self.reader.readtext(
                image,
                detail=1,
                paragraph=False,
                decoder="greedy",
                batch_size=1,
                workers=0,
            )
            torch.cuda.synchronize(idx)
        except torch.cuda.OutOfMemoryError as exc:
            raise RequestRefusal("cuda_oom", short_error(exc), exit_after=True)
        except RuntimeError as exc:
            if "out of memory" in str(exc).lower():
                raise RequestRefusal("cuda_oom", short_error(exc), exit_after=True)
            raise RequestRefusal("worker_internal", f"RuntimeError: {short_error(exc)}")
        except Exception as exc:
            raise RequestRefusal("worker_internal", f"{type(exc).__name__}: {short_error(exc)}")
        latency_ms = round((time.perf_counter() - started) * 1000.0, 3)
        memory = self._cuda_memory()
        if max(memory["peak_allocated_mib"], memory["reserved_mib"]) > self.budget_mib + 0.05:
            raise RequestRefusal(
                "vram_budget_exceeded",
                f"inference used peak {memory['peak_allocated_mib']} MiB / reserved {memory['reserved_mib']} MiB above budget {self.budget_mib} MiB",
                exit_after=True,
            )
        regions: list[dict] = []
        for item in found:
            try:
                bbox, text, confidence = item[0], str(item[1]), float(item[2])
                points = [[round(float(pt[0]), 2), round(float(pt[1]), 2)] for pt in bbox]
            except Exception as exc:
                raise RequestRefusal("invalid_engine_output", f"unexpected EasyOCR result shape: {short_error(exc)}")
            if len(points) != 4 or not all(math.isfinite(v) for pt in points for v in pt):
                raise RequestRefusal("invalid_engine_output", "bbox must be four finite 2D points")
            if not math.isfinite(confidence) or confidence < 0.0 or confidence > 1.0:
                raise RequestRefusal("invalid_engine_output", "confidence must be finite in [0, 1]")
            if confidence < self.min_confidence or not text:
                continue
            regions.append({
                "text": text[:MAX_TEXT_CHARS],
                "bbox": points,
                "confidence": round(confidence, 4),
            })
        if len(regions) > MAX_REGIONS:
            raise RequestRefusal("invalid_engine_output", "region count exceeds MAX_REGIONS")
        return regions, latency_ms, memory


def refused_base(request_id: str, generation: int, expires_at_ms: int, code: str, message: str) -> dict:
    return {
        "type": "result", "status": "refused", "request_id": request_id,
        "generation": generation, "expires_at_ms": expires_at_ms,
        "code": code, "message": message, "cpu_fallback": False, "retry_local": False,
    }


def handle_request(req: dict, session: OcrSession, args: argparse.Namespace) -> tuple[dict, bool]:
    """Return (response, exit_after). The response is always flushed by the caller."""
    request_id = req.get("request_id")
    gen = req.get("generation")
    expires = req.get("expires_at_ms")
    if (not isinstance(request_id, str) or not (1 <= len(request_id) <= 64)
            or not isinstance(gen, int) or isinstance(gen, bool) or gen < 0
            or not isinstance(expires, int) or isinstance(expires, bool) or expires <= 0):
        return ({
            "type": "result", "status": "refused", "request_id": request_id if isinstance(request_id, str) else "",
            "generation": gen if isinstance(gen, int) and not isinstance(gen, bool) else 0,
            "expires_at_ms": expires if isinstance(expires, int) and not isinstance(expires, bool) else 0,
            "code": "invalid_request", "message": "request_id, generation and expires_at_ms are required",
            "cpu_fallback": False, "retry_local": False,
        }, False)
    started = now_ms()
    if started >= expires:
        return ({
            "type": "result", "status": "expired", "request_id": request_id,
            "generation": gen, "expires_at_ms": expires,
            "reason": "expired_before_inference", "observed_at_ms": started,
        }, False)
    image = req.get("image")
    if not isinstance(image, dict):
        return refused_base(request_id, gen, expires, "invalid_request", "image object is required"), False
    if image.get("format") != "rgba8":
        return refused_base(request_id, gen, expires, "invalid_request", "only rgba8 frames are accepted"), False
    width, height = image.get("width"), image.get("height")
    if (not isinstance(width, int) or isinstance(width, bool) or not isinstance(height, int) or isinstance(height, bool)
            or not (1 <= width <= MAX_DIM) or not (1 <= height <= MAX_DIM)):
        return refused_base(request_id, gen, expires, "invalid_request", "width/height must be integers in 1..=4096"), False
    expected = width * height * 4
    if expected > session.max_frame_bytes:
        return refused_base(request_id, gen, expires, "frame_too_large", "decoded RGBA8 frame exceeds max_frame_bytes"), False
    data = image.get("data")
    if not isinstance(data, str) or len(data) > (expected + 2) // 3 * 4 + 8:
        return refused_base(request_id, gen, expires, "invalid_request", "image.data is not a base64 rgba8 payload of the declared size"), False
    try:
        raw = base64.b64decode(data, validate=True)
    except Exception:
        return refused_base(request_id, gen, expires, "invalid_request", "image.data is not valid base64"), False
    if len(raw) != expected:
        return refused_base(request_id, gen, expires, "invalid_request", "rgba8 byte length does not match width*height*4"), False
    try:
        regions, latency_ms, memory = session.recognize_raw(raw, width, height)
    except RequestRefusal as refusal:
        message = refusal.message
        return refused_base(request_id, gen, expires, refusal.code, message), refusal.exit_after
    completed = now_ms()
    if completed >= expires:
        return ({
            "type": "result", "status": "expired", "request_id": request_id,
            "generation": gen, "expires_at_ms": expires,
            "reason": "expired_after_inference", "observed_at_ms": completed,
        }, False)
    return ({
        "type": "result", "status": "ok", "request_id": request_id,
        "generation": gen, "expires_at_ms": expires,
        "completed_at_ms": completed, "width": width, "height": height,
        "regions": regions, "latency_ms": latency_ms,
        "memory": {k: memory[k] for k in ("budget_mib", "peak_allocated_mib", "allocated_mib", "reserved_mib", "free_mib")},
    }, False)


def levenshtein(a: str, b: str) -> int:
    previous = list(range(len(b) + 1))
    for i, ca in enumerate(a, 1):
        current = [i]
        for j, cb in enumerate(b, 1):
            current.append(min(previous[j] + 1, current[j - 1] + 1, previous[j - 1] + (ca != cb)))
        previous = current
    return previous[-1]


def self_test(session: OcrSession, runs: int) -> int:
    from make_fixture import GROUND_TRUTH, WIDTH, HEIGHT, render_synthetic_ui, rgba8_bytes
    image = render_synthetic_ui()
    raw = rgba8_bytes(image)
    load_memory = session.after_load_memory
    results = []
    for index in range(runs):
        started = time.perf_counter()
        try:
            regions, latency_ms, memory = session.recognize_raw(raw, WIDTH, HEIGHT)
        except RequestRefusal as refusal:
            emit({"type": "error", "code": refusal.code, "message": refusal.message,
                  "details": {"budget_mib": session.budget_mib, "phase": "inference", "run": index}})
            return EXIT_CUDA_OOM if refusal.code == "cuda_oom" else EXIT_VRAM_BUDGET_EXCEEDED
        elapsed_ms = round((time.perf_counter() - started) * 1000.0, 3)
        texts = [r["text"] for r in regions]
        matched = [truth for truth in GROUND_TRUTH if truth in texts]
        char_total = sum(len(truth) for truth in GROUND_TRUTH)
        char_distance = sum(min(levenshtein(truth, candidate) for candidate in (texts or [""])) for truth in GROUND_TRUTH)
        results.append({
            "run": index,
            "wall_ms": elapsed_ms,
            "inference_ms": latency_ms,
            "memory": memory,
            "region_count": len(regions),
            "regions": regions,
            "texts": texts,
            "exact_lines": len(matched),
            "ground_truth_lines": len(GROUND_TRUTH),
            "all_exact": len(matched) == len(GROUND_TRUTH),
            "char_accuracy": round(1.0 - char_distance / max(1, char_total), 4),
        })
    wall = sorted(r["wall_ms"] for r in results)
    def pct(values: list[float], q: float) -> float:
        ordered = sorted(values)
        return ordered[min(len(ordered) - 1, max(0, math.ceil(q * len(ordered)) - 1))]
    evidence = {
        "evidence": "local_ocr_worker_self_test",
        "protocol": PROTOCOL,
        "generated_at_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "fixture": "synthetic deterministic Pillow UI 960x540; no user capture",
        "environment": {
            "os": platform.platform(),
            "python": sys.version.split()[0],
            "torch": session.torch.__version__,
            "easyocr": getattr(session.easyocr, "__version__", "unknown"),
            "cuda_runtime": session.torch.version.cuda,
            "device_name": session.device_name,
        },
        "worker": session.ready_info(),
        "after_load_memory": load_memory,
        "ground_truth": GROUND_TRUTH,
        "runs": results,
        "summary": {
            "runs": runs,
            "all_runs_exact": all(r["all_exact"] for r in results),
            "min_char_accuracy": min(r["char_accuracy"] for r in results),
            "wall_ms": {"min": min(wall), "p50": pct(wall, 0.5), "p95": pct(wall, 0.95), "max": max(wall)},
            "first_run_wall_ms": results[0]["wall_ms"] if results else None,
            "warm_wall_ms": [r["wall_ms"] for r in results[1:]],
        },
    }
    emit(evidence)
    return EXIT_OK


def main() -> int:
    try:
        sys.stdout.reconfigure(encoding="utf-8")
        sys.stderr.reconfigure(encoding="utf-8")
        sys.stdin.reconfigure(encoding="utf-8")
    except Exception:
        pass
    ap = argparse.ArgumentParser(description="CUDA-only local EasyOCR operator worker")
    ap.add_argument("--vram-budget-mib", type=int, default=1024)
    ap.add_argument("--model-dir", default="~/.EasyOCR/model")
    ap.add_argument("--languages", default="ch_sim,en")
    ap.add_argument("--device-index", type=int, default=0)
    ap.add_argument("--max-frame-bytes", type=int, default=24 * 1024 * 1024)
    ap.add_argument("--min-confidence", type=float, default=0.0)
    ap.add_argument("--self-test", action="store_true", help="run the synthetic evidence benchmark and exit")
    ap.add_argument("--runs", type=int, default=4)
    args = ap.parse_args()
    if args.vram_budget_mib < 1 or args.runs < 1 or args.max_frame_bytes < 1:
        emit({"type": "error", "code": "bad_args", "message": "budgets and run counts must be positive"})
        return EXIT_BAD_ARGS
    try:
        session = OcrSession(args)
    except StartupRefusal as refusal:
        emit({"type": "error", "code": refusal.code, "message": refusal.message, "details": refusal.details})
        return refusal.exit_code
    except Exception as exc:
        emit({"type": "error", "code": "worker_internal",
              "message": f"{type(exc).__name__}: {short_error(exc)}"})
        return EXIT_INTERNAL
    if args.self_test:
        return self_test(session, args.runs)
    emit(session.ready_info())
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        if len(line) > (session.max_frame_bytes + 2) // 3 * 4 + 4096:
            emit({"type": "error", "code": "frame_too_large", "message": "request line exceeds max_frame_bytes"})
            continue
        try:
            req = json.loads(line)
        except Exception:
            emit({"type": "error", "code": "invalid_json", "message": "request is not valid JSON"})
            continue
        if not isinstance(req, dict):
            emit({"type": "error", "code": "invalid_request", "message": "request must be a JSON object"})
            continue
        if req.get("type") == "shutdown":
            break
        if req.get("type") not in (None, "recognize"):
            emit({"type": "error", "code": "invalid_request", "message": "unknown request type"})
            continue
        response, exit_after = handle_request(req, session, args)
        emit(response)
        if exit_after:
            return EXIT_CUDA_OOM if response.get("code") == "cuda_oom" else EXIT_VRAM_BUDGET_EXCEEDED
    return EXIT_OK


if __name__ == "__main__":
    raise SystemExit(main())