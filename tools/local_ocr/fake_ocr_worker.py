#!/usr/bin/env python3
"""Deterministic stand-in for ocr_worker.py using the SAME newline JSON protocol.

This fake never loads torch or a model and never touches a GPU. It exists so the
Rust bridge and the Host/Trigger semantics tests can run on machines without CUDA.
Real inference evidence is produced separately by ocr_worker.py --self-test and
the ignored real-GPU integration test.

Test-only hooks (all off by default, so normal protocol behavior is unchanged):
  --start-marker PATH   write {"pid", "request_id", "generation", "delay_ms", ...}
                        immediately BEFORE the delay sleep executes
  --dump-env PATH       write the sorted names of this child's environment
  --oversize-bytes N    emit one unterminated response line larger than N
  --anomaly KIND        tamper with the result line (invalid_json, unknown_status,
                        wrong_generation, wrong_request_id, wrong_expires,
                        bad_confidence, bad_bbox, over_budget_memory,
                        reserved_over_budget, nan_confidence, text_too_long,
                        too_many_regions, crash)
  --bad-ready KIND      tamper with the ready line (budget, engine, device,
                        network, protocol)
  --mode hang           emit ready, read the request, then sleep 30 s before
                        answering (recognize response-wait timeout/cancel test)
  --mode no-read        emit ready, then never read stdin (write-block test)
  --lifecycle-log PATH  append one JSON line per process/request lifecycle event:
                        ready (once per child, with pid) and request (one per
                        fully validated recognize line); append-only test hook
  --anomaly-after N     apply --anomaly only from the Nth recognize request
                        onward (1-based; 0 keeps the existing every-request mode)
"""
from __future__ import annotations

import argparse
import base64
import json
import os
import sys
import time

PROTOCOL = 1


def now_ms() -> int:
    return int(time.time() * 1000)


def emit(obj: dict) -> None:
    sys.stdout.write(json.dumps(obj, ensure_ascii=False, separators=(",", ":"), allow_nan=True) + "\n")
    sys.stdout.flush()


def write_json_file(path: str, obj: dict) -> None:
    tmp = path + ".tmp"
    with open(tmp, "w", encoding="utf-8") as fh:
        json.dump(obj, fh, ensure_ascii=False, separators=(",", ":"))
    os.replace(tmp, path)


def append_lifecycle(path: str | None, event: str, **fields) -> None:
    """Append-only lifecycle observation for the warm-reuse bridge test."""
    if not path:
        return
    entry = {"event": event, "pid": os.getpid(), **fields}
    with open(path, "a", encoding="utf-8") as fh:
        fh.write(json.dumps(entry, ensure_ascii=False, separators=(",", ":")) + "\n")


def main() -> int:
    try:
        sys.stdout.reconfigure(encoding="utf-8")
        sys.stderr.reconfigure(encoding="utf-8")
    except Exception:
        pass
    ap = argparse.ArgumentParser()
    ap.add_argument("--vram-budget-mib", type=int, default=1024)
    ap.add_argument("--max-frame-bytes", type=int, default=24 * 1024 * 1024)
    ap.add_argument("--model-dir", default=None)
    ap.add_argument("--mode", choices=["ok", "refuse", "hang", "no-read"], default="ok")
    ap.add_argument("--delay-ms", type=int, default=0)
    ap.add_argument("--refuse-code", default="cuda_oom")
    ap.add_argument("--startup-refuse-code", default=None)
    ap.add_argument("--start-marker", default=None)
    ap.add_argument("--dump-env", default=None)
    ap.add_argument("--oversize-bytes", type=int, default=0)
    ap.add_argument("--anomaly", default=None)
    ap.add_argument("--anomaly-after", type=int, default=0)
    ap.add_argument("--bad-ready", default=None)
    ap.add_argument("--lifecycle-log", default=None)
    args, _unknown = ap.parse_known_args()
    budget = int(args.vram_budget_mib)
    if args.dump_env:
        with open(args.dump_env, "w", encoding="utf-8") as fh:
            json.dump(sorted(os.environ.keys()), fh)
    if args.startup_refuse_code:
        emit({
            "type": "error", "code": args.startup_refuse_code,
            "message": "deterministic fake startup refusal",
            "details": {"budget_mib": budget, "free_mib": 128.0},
        })
        return 3
    ready = {
        "type": "ready", "protocol": PROTOCOL, "engine": "easyocr", "engine_version": "fixture-fake",
        "torch_version": "0", "cuda_version": "0", "device": "cuda:0",
        "device_name": "deterministic fake worker (no GPU used)",
        "vram": {"budget_mib": budget, "total_mib": 8187.5, "free_mib_before_load": 7106.0,
                 "allocated_mib": 0.0, "reserved_mib": 0.0},
        "models": {"detector": "fake", "recognizer": "fake", "quantize": False},
        "load_ms": 0.0, "network": "offline_downloads_disabled",
    }
    if args.bad_ready == "budget":
        ready["vram"]["budget_mib"] = budget + 1
    elif args.bad_ready == "engine":
        ready["engine"] = "other-engine"
    elif args.bad_ready == "device":
        ready["device"] = "cudafake:0"
    elif args.bad_ready == "network":
        ready["network"] = "downloads_enabled"
    elif args.bad_ready == "protocol":
        ready["protocol"] = 2
    elif args.bad_ready == "missing-vram":
        ready.pop("vram", None)
    append_lifecycle(args.lifecycle_log, "ready", engine_version=ready.get("engine_version"))
    emit(ready)
    if args.mode == "no-read":
        while True:
            time.sleep(30.0)
    request_index = 0
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
        except Exception:
            emit({"type": "error", "code": "invalid_json", "message": "request is not JSON"})
            continue
        if req.get("type") == "shutdown":
            break
        request_index += 1
        request_id = str(req.get("request_id", ""))[:64]
        gen = req.get("generation")
        exp = req.get("expires_at_ms")
        if not isinstance(gen, int) or isinstance(gen, bool) or not isinstance(exp, int):
            emit({"type": "result", "status": "refused", "request_id": request_id,
                  "generation": gen if isinstance(gen, int) else 0, "expires_at_ms": exp if isinstance(exp, int) else 0,
                  "code": "invalid_request", "message": "generation/expires_at_ms must be integers"})
            continue
        base = {"type": "result", "request_id": request_id, "generation": gen, "expires_at_ms": exp}
        started = now_ms()
        if started >= exp:
            emit({**base, "status": "expired", "reason": "expired_before_inference", "observed_at_ms": started})
            continue
        image = req.get("image") or {}
        if image.get("format") != "rgba8":
            emit({**base, "status": "refused", "code": "invalid_request", "message": "only rgba8 frames are accepted"})
            continue
        width, height = image.get("width"), image.get("height")
        if not isinstance(width, int) or not isinstance(height, int) or width < 1 or height < 1 or width > 4096 or height > 4096:
            emit({**base, "status": "refused", "code": "invalid_request", "message": "bad frame dimensions"})
            continue
        try:
            raw = base64.b64decode(image.get("data", ""), validate=True)
        except Exception:
            emit({**base, "status": "refused", "code": "invalid_request", "message": "frame data is not base64"})
            continue
        if len(raw) != width * height * 4:
            emit({**base, "status": "refused", "code": "invalid_request", "message": "rgba8 length mismatch"})
            continue
        if len(raw) > args.max_frame_bytes:
            emit({**base, "status": "refused", "code": "frame_too_large", "message": "frame exceeds max_frame_bytes"})
            continue
        append_lifecycle(args.lifecycle_log, "request", request_id=request_id, generation=gen)
        if args.oversize_bytes > 0:
            sys.stdout.write("{" + "x" * args.oversize_bytes)
            sys.stdout.flush()
            time.sleep(30.0)
        if args.start_marker:
            # This is written after the request has been fully read and
            # validated, immediately before entering the delay sleep.
            write_json_file(args.start_marker, {
                "pid": os.getpid(), "request_id": request_id, "generation": gen,
                "expires_at_ms": exp, "started_at_ms": started,
                "delay_ms": args.delay_ms, "mode": args.mode,
            })
        if args.mode == "hang":
            time.sleep(30.0)
        elif args.delay_ms > 0:
            time.sleep(args.delay_ms / 1000.0)
        completed = now_ms()
        if completed >= exp:
            emit({**base, "status": "expired", "reason": "expired_after_inference", "observed_at_ms": completed})
            continue
        if args.mode == "refuse":
            emit({**base, "status": "refused", "code": args.refuse_code,
                  "message": "deterministic fake local OCR refusal"})
            continue
        x1, x2 = min(6.0, width * 0.25), min(46.0, width * 0.75)
        y1, y2 = min(8.0, height * 0.2), min(20.0, height * 0.45)
        response = {
            **base, "status": "ok", "completed_at_ms": completed,
            "width": width, "height": height,
            "latency_ms": round(max(0.0, completed - started), 3),
            "regions": [
                {"text": f"frame {width}x{height}", "bbox": [[x1, y1], [x2, y1], [x2, y2], [x1, y2]], "confidence": 0.98},
                {"text": "保存更改", "bbox": [[8.0, min(28.0, height - 20.0)], [50.0, min(28.0, height - 20.0)], [50.0, min(42.0, height - 4.0)], [8.0, min(42.0, height - 4.0)]], "confidence": 0.91},
            ],
            "memory": {"budget_mib": budget, "peak_allocated_mib": 0.0, "allocated_mib": 0.0, "reserved_mib": 0.0, "free_mib": 0.0},
        }
        anomaly = args.anomaly if (args.anomaly and (args.anomaly_after <= 0 or request_index >= args.anomaly_after)) else None
        if anomaly == "invalid_json":
            sys.stdout.write("this is not json\n")
            sys.stdout.flush()
            continue
        if anomaly == "unknown_status":
            response["status"] = "maybe"
        elif anomaly == "wrong_generation":
            response["generation"] = gen + 1
        elif anomaly == "wrong_request_id":
            response["request_id"] = request_id + "-stale"
        elif anomaly == "wrong_expires":
            response["expires_at_ms"] = exp + 1
        elif anomaly == "bad_confidence":
            response["regions"][0]["confidence"] = 1.5
        elif anomaly == "bad_bbox":
            response["regions"][0]["bbox"] = response["regions"][0]["bbox"][:3]
        elif anomaly == "over_budget_memory":
            response["memory"]["peak_allocated_mib"] = float(budget) + 50.0
        elif anomaly == "reserved_over_budget":
            response["memory"]["reserved_mib"] = float(budget) + 50.0
        elif anomaly == "nan_confidence":
            # json.dumps(..., allow_nan=True) emits the non-standard NaN token;
            # the Rust side must never accept it as a confidence.
            response["regions"][0]["confidence"] = float("nan")
        elif anomaly == "text_too_long":
            response["regions"][0]["text"] = "x" * 2049
        elif anomaly == "too_many_regions":
            response["regions"] = [response["regions"][0] for _ in range(257)]
        elif anomaly == "crash":
            sys.stderr.write("fake-stderr-marker: worker crashed in the fake test\n")
            sys.stderr.flush()
            return 7
        emit(response)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
