#!/usr/bin/env python3
"""Deterministic stand-in for ocr_worker.py using the SAME newline JSON protocol.

This fake never loads torch or a model and never touches a GPU. It exists so the
Rust bridge and the Host/Trigger semantics tests can run on machines without CUDA.
Real inference evidence is produced separately by ocr_worker.py --self-test and
the ignored real-GPU integration test.
"""
from __future__ import annotations

import argparse
import base64
import json
import sys
import time

PROTOCOL = 1


def now_ms() -> int:
    return int(time.time() * 1000)


def emit(obj: dict) -> None:
    sys.stdout.write(json.dumps(obj, ensure_ascii=False, separators=(",", ":")) + "\n")
    sys.stdout.flush()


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
    ap.add_argument("--mode", choices=["ok", "refuse", "hang"], default="ok")
    ap.add_argument("--delay-ms", type=int, default=0)
    ap.add_argument("--refuse-code", default="cuda_oom")
    ap.add_argument("--startup-refuse-code", default=None)
    args, _unknown = ap.parse_known_args()
    budget = int(args.vram_budget_mib)
    if args.startup_refuse_code:
        emit({
            "type": "error", "code": args.startup_refuse_code,
            "message": "deterministic fake startup refusal",
            "details": {"budget_mib": budget, "free_mib": 128.0},
        })
        return 3
    emit({
        "type": "ready", "protocol": PROTOCOL, "engine": "fake-easyocr", "engine_version": "fixture",
        "torch_version": "0", "cuda_version": "0", "device": "cuda:0",
        "device_name": "deterministic fake worker (no GPU used)",
        "vram": {"budget_mib": budget, "total_mib": 8187.5, "free_mib_before_load": 7106.0,
                 "allocated_mib": 0.0, "reserved_mib": 0.0},
        "models": {"detector": "fake", "recognizer": "fake", "quantize": False},
        "load_ms": 0.0, "network": "offline",
    })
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
        emit({**base, "status": "ok", "completed_at_ms": completed,
              "width": width, "height": height,
              "latency_ms": round(max(0.0, completed - started), 3),
              "regions": [
                  {"text": f"frame {width}x{height}", "bbox": [[x1, y1], [x2, y1], [x2, y2], [x1, y2]], "confidence": 0.98},
                  {"text": "保存更改", "bbox": [[8.0, min(28.0, height - 20.0)], [50.0, min(28.0, height - 20.0)], [50.0, min(42.0, height - 4.0)], [8.0, min(42.0, height - 4.0)]], "confidence": 0.91},
              ],
              "memory": {"budget_mib": budget, "peak_allocated_mib": 0.0, "allocated_mib": 0.0, "reserved_mib": 0.0, "free_mib": 0.0}})
    return 0


if __name__ == "__main__":
    raise SystemExit(main())