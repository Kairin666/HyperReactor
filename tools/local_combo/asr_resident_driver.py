#!/usr/bin/env python3
"""Additive resident JSONL driver for the unmodified local_audio ASR backend.

Why this file exists
--------------------
Upstream `python -m local_audio serve-jsonl` builds one LocalAudioWorker and
passes every `transcribe` op to its single LocalAudioPipeline.  `run_wav`
ends with worker.finish() -> pipeline.flush(), which sets pipeline._closed and
flushes the VAD.  A second `transcribe` op therefore returns
{"event":"error","code":"PipelineClosedError"}; upstream serve-jsonl is a
one-transcribe CLI, although its JSONL scaffolding looks reusable.

This driver does not modify tools/local_audio.  It imports the same upstream
classes and loads the FasterWhisperBackend model exactly once (so CUDA model
memory stays resident), then wraps that single backend in a fresh upstream
LocalAudioWorker + SileroVad per transcribe request.  This is the same
per-utterance pipeline/VAD state that a fresh run would create, without
reloading the ASR model from disk.  The JSONL surface is the upstream one:

  ready event: {"event":"ready","schema":"hyperreactor.local_audio.jsonl_worker/1","stats":{...}}
  {"op":"stats"} -> {"event":"stats","stats":{...}}   (stats of last request's worker, or probe)
  {"op":"transcribe","wav":"...","pace":false} -> upstream transcribe_result shape
  {"op":"shutdown"} -> {"event":"bye"} and exit 0

All paths come from arguments/env (no paths or usernames embedded).
Run with the external audio venv Python.
"""
from __future__ import annotations

import argparse
import json
import os
import sys
import time
from pathlib import Path

AUDIO_DIR = Path(__file__).resolve().parents[1] / "local_audio"
if str(AUDIO_DIR) not in sys.path:
    sys.path.insert(0, str(AUDIO_DIR))

from local_audio.asr import AsrError, FasterWhisperBackend  # noqa: E402
from local_audio.audio import TARGET_RATE, read_wav_pcm16  # noqa: E402
from local_audio.cli import run_wav  # noqa: E402
from local_audio.events import SourceInfo  # noqa: E402
from local_audio.vad import SileroVad  # noqa: E402
from local_audio.worker import LocalAudioWorker  # noqa: E402

DRIVER_SCHEMA = "hyperreactor.local_combo.asr_driver/1"


def emit(obj: dict) -> None:
    sys.stdout.write(json.dumps(obj, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="Resident-backend JSONL ASR driver over unmodified local_audio")
    parser.add_argument("--asr", choices=["faster-whisper"], default="faster-whisper")
    parser.add_argument("--device", choices=["cuda"], default="cuda")
    parser.add_argument("--model", default="tiny")
    parser.add_argument("--gpu-budget-mib", type=int, default=None)
    parser.add_argument("--cache-dir", default=os.environ.get("HR_LOCAL_AUDIO_CACHE"))
    parser.add_argument("--cuda-libs-dir", default=os.environ.get("HR_AUDIO_CUDA_LIBS_DIR"))
    parser.add_argument("--language", default=None)
    parser.add_argument("--chunk-ms", type=int, default=100)
    parser.add_argument("--partial-interval-ms", type=int, default=300)
    parser.add_argument("--partial-min-audio-ms", type=int, default=500)
    parser.add_argument("--max-queue", type=int, default=64)
    parser.add_argument("--max-pending", type=int, default=8)
    parser.add_argument("--max-utterance-bytes", type=int, default=8192)
    parser.add_argument("--first-utterance-id", type=int, default=1001)
    parser.add_argument("--pace", action="store_true")
    return parser


class ResidentAsrServer:
    def __init__(self, args: argparse.Namespace):
        if not args.cache_dir:
            raise AsrError("cache_dir_required", "set --cache-dir or HR_LOCAL_AUDIO_CACHE")
        self.args = args
        self.cache_dir = args.cache_dir
        self.silero_path = os.path.join(args.cache_dir, "models", "silero", "silero_vad.onnx")
        self.backend = FasterWhisperBackend(
            args.model,
            device=args.device,
            gpu_budget_mib=args.gpu_budget_mib,
            download_root=os.path.join(args.cache_dir, "models", "faster-whisper"),
            cuda_libs_dir=args.cuda_libs_dir,
            language=args.language,
        )
        self.probe = self._new_worker("pending", False)
        self.last_worker = None
        self.transcribe_count = 0

    def _new_worker(self, source_id: str, paced: bool) -> LocalAudioWorker:
        args = self.args
        vad = SileroVad(self.silero_path)
        source = SourceInfo("wav_file_chunks", source_id, TARGET_RATE, 1, "monotonic_us", bool(paced))
        return LocalAudioWorker(
            self.backend,
            vad,
            source,
            max_queue=args.max_queue,
            ttl_partial_us=1_500_000,
            ttl_final_us=10_000_000,
            partial_interval_ms=args.partial_interval_ms,
            partial_min_audio_ms=args.partial_min_audio_ms,
            first_utterance_id=args.first_utterance_id,
            language=args.language,
            barge_in_mode="none",
            admission_open=True,
            max_pending=args.max_pending,
            max_utterance_bytes=args.max_utterance_bytes,
        )

    def stats(self) -> dict:
        worker = self.last_worker if self.last_worker is not None else self.probe
        stats = worker.stats()
        stats["driver"] = {
            "schema": DRIVER_SCHEMA,
            "mode": "resident_backend_fresh_worker_per_transcribe",
            "transcribe_count": self.transcribe_count,
            "backend_reused": True,
            "note": "upstream local_audio serve-jsonl closes its pipeline after one transcribe; this additive driver keeps one loaded FasterWhisperBackend and creates a fresh upstream LocalAudioWorker/SileroVad per request",
        }
        return stats

    def transcribe(self, req: dict) -> dict:
        wav_path = req.get("wav")
        if not wav_path:
            return {"event": "error", "code": "wav_required"}
        wav = read_wav_pcm16(wav_path)
        pace = bool(req.get("pace", self.args.pace))
        worker = self._new_worker(wav.source_id, pace)
        self.transcribe_count += 1
        events, results, wall_ms = run_wav(worker, wav, int(req.get("chunk_ms", self.args.chunk_ms)), pace)
        self.last_worker = worker
        return {
            "event": "transcribe_result",
            "source_id": wav.source_id,
            "wall_ms": round(wall_ms, 3),
            "event_counts": {
                "partial": sum(1 for e in events if e.kind == "partial"),
                "final": sum(1 for e in events if e.kind == "final"),
            },
            "finals": [{"utterance_id": e.utterance_id, "revision": e.revision, "text": e.text} for e in events if e.kind == "final"],
            "acks": [
                {"event_kind": r.event_kind, "utterance_id": r.utterance_id, "ack_kind": r.ack.kind if r.ack else None,
                 "reason": r.reason or (r.ack.reason if r.ack else None), "round": r.ack.round if r.ack else None}
                for r in results
            ],
            "stats": worker.stats(),
            "driver": {
                "schema": DRIVER_SCHEMA,
                "request_index": self.transcribe_count,
                "fresh_worker_per_request": True,
                "backend_reused": True,
            },
        }


def main() -> int:
    for stream in (sys.stdout, sys.stderr, sys.stdin):
        try:
            stream.reconfigure(encoding="utf-8")
        except Exception:
            pass
    args = build_parser().parse_args()
    try:
        server = ResidentAsrServer(args)
    except AsrError as error:
        emit({"event": "error", **error.to_dict()})
        return 4
    except Exception as error:  # noqa: BLE001
        emit({"event": "error", "error": "cli_error", "code": type(error).__name__, "message": str(error)[:240]})
        return 4
    emit({"event": "ready", "schema": "hyperreactor.local_audio.jsonl_worker/1", "stats": server.stats()})
    for raw_line in sys.stdin:
        line = raw_line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
        except json.JSONDecodeError:
            emit({"event": "error", "code": "invalid_json"})
            continue
        op = req.get("op")
        try:
            if op == "stats":
                emit({"event": "stats", "stats": server.stats()})
            elif op == "transcribe":
                emit(server.transcribe(req))
            elif op == "shutdown":
                emit({"event": "bye"})
                break
            else:
                emit({"event": "error", "code": "unknown_op"})
        except AsrError as error:
            emit({"event": "error", **error.to_dict()})
        except Exception as error:  # noqa: BLE001
            emit({"event": "error", "code": type(error).__name__, "message": str(error)[:200]})
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
