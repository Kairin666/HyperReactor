"""Command-line entry: local audio probe, WAV-chunk run, resident JSONL worker."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import subprocess
import sys
import time
from pathlib import Path
from typing import Any, Callable, Iterable, Optional

from .asr import (
    AsrError,
    FasterWhisperBackend,
    GpuBudgetExceeded,
    SherpaOnlineBackend,
    check_gpu_budget,
    query_gpu_memory_mib,
)
from .audio import TARGET_RATE, WavAudio, paced_chunks, probe_microphone, read_wav_pcm16
from .bridge import BridgeResult
from .events import SourceInfo, TranscriptEvent
from .vad import EnergyVad, SileroVad
from .worker import LocalAudioWorker

SHERPA_DIR = "sherpa-onnx-streaming-zipformer-small-bilingual-zh-en-2023-02-16"


def _add_worker_args(p: argparse.ArgumentParser) -> None:
    p.add_argument("--asr", choices=["faster-whisper", "sherpa"], default="faster-whisper")
    p.add_argument("--device", choices=["cuda", "cpu"], required=True,
                   help="explicit execution device; there is no automatic CPU fallback")
    p.add_argument("--model", default="tiny",
                   help="faster-whisper model name (tiny, tiny.en, ...); ignored for sherpa")
    p.add_argument("--gpu-budget-mib", type=int, default=None,
                   help="required positive GPU MiB budget when --device cuda; refusal is typed")
    p.add_argument("--cache-dir", default=None,
                   help="external model cache root (default: HR_LOCAL_AUDIO_CACHE)")
    p.add_argument("--model-dir", default=None,
                   help="optional sherpa model directory (default: <cache>/models/sherpa/<SHERPA_DIR>)")
    p.add_argument("--silero-model", default=None,
                   help="optional Silero ONNX path (default: <cache>/models/silero/silero_vad.onnx)")
    p.add_argument("--vad", choices=["silero", "energy"], default="silero")
    p.add_argument("--cuda-libs-dir", default=None,
                   help="directory with CUDA 12 cuBLAS/cuDNN DLLs for CTranslate2 (or HR_AUDIO_CUDA_LIBS_DIR)")
    p.add_argument("--language", default=None, help="ASR language hint (e.g. en, zh); default auto")
    p.add_argument("--chunk-ms", type=int, default=100)
    p.add_argument("--partial-interval-ms", type=int, default=300)
    p.add_argument("--partial-min-audio-ms", type=int, default=500)
    p.add_argument("--ttl-partial-ms", type=int, default=1500)
    p.add_argument("--ttl-final-ms", type=int, default=10000)
    p.add_argument("--max-queue", type=int, default=64)
    p.add_argument("--max-pending", type=int, default=8)
    p.add_argument("--max-utterance-bytes", type=int, default=8192)
    p.add_argument("--admission", choices=["open", "closed"], default="open",
                   help="simulated host voice-lane capacity for deterministic demos")
    p.add_argument("--barge-in", choices=["none", "redirect", "stop"], default="none")
    p.add_argument("--first-utterance-id", type=int, default=1001)
    p.add_argument("--compute-type", default=None, help="override faster-whisper compute type")
    p.add_argument("--num-threads", type=int, default=2, help="sherpa CPU threads")
    p.add_argument("--beam-size", type=int, default=5)
    p.add_argument("--partial-beam-size", type=int, default=1)
    p.add_argument("--local-files-only", action="store_true")
    p.add_argument("--pace", action="store_true", help="pace real WAV chunks on a monotonic schedule")
    p.add_argument("--energy-threshold", type=float, default=0.02)


def _build_backend(args: argparse.Namespace) -> Any:
    """Construct the one expensive ASR backend (kept resident by serve-jsonl)."""
    cache = args.cache_dir or os.environ.get("HR_LOCAL_AUDIO_CACHE")
    if args.asr == "faster-whisper":
        if not cache:
            raise AsrError("cache_dir_required", "set --cache-dir or HR_LOCAL_AUDIO_CACHE")
        download_root = os.path.join(cache, "models", "faster-whisper")
        return FasterWhisperBackend(
            args.model,
            device=args.device,
            gpu_budget_mib=args.gpu_budget_mib,
            compute_type=args.compute_type,
            download_root=download_root,
            cuda_libs_dir=args.cuda_libs_dir or os.environ.get("HR_AUDIO_CUDA_LIBS_DIR"),
            language=args.language,
            beam_size=args.beam_size,
            partial_beam_size=args.partial_beam_size,
            local_files_only=args.local_files_only,
        )
    model_dir = args.model_dir
    if not model_dir:
        if not cache:
            raise AsrError("cache_dir_required", "set --cache-dir, --model-dir or HR_LOCAL_AUDIO_CACHE")
        model_dir = os.path.join(cache, "models", "sherpa", SHERPA_DIR)
    return SherpaOnlineBackend(model_dir, device=args.device, num_threads=args.num_threads)


def _build_vad(args: argparse.Namespace) -> Any:
    """Construct a fresh streaming VAD; a flushed VAD instance is closed."""
    if args.vad == "silero":
        cache = args.cache_dir or os.environ.get("HR_LOCAL_AUDIO_CACHE")
        silero = args.silero_model
        if not silero:
            if not cache:
                raise AsrError("cache_dir_required", "set --silero-model or HR_LOCAL_AUDIO_CACHE")
            silero = os.path.join(cache, "models", "silero", "silero_vad.onnx")
        return SileroVad(silero)
    return EnergyVad(threshold_rms=args.energy_threshold)


def _build_worker(args: argparse.Namespace, *, backend: Any = None) -> LocalAudioWorker:
    if backend is None:
        backend = _build_backend(args)
    vad = _build_vad(args)

    source = SourceInfo(
        kind="wav_file_chunks",
        id="pending",
        sample_rate_hz=TARGET_RATE,
        channels=1,
        clock="monotonic_us",
        paced=bool(args.pace),
    )
    return LocalAudioWorker(
        backend,
        vad,
        source,
        max_queue=args.max_queue,
        ttl_partial_us=args.ttl_partial_ms * 1000,
        ttl_final_us=args.ttl_final_ms * 1000,
        partial_interval_ms=args.partial_interval_ms,
        partial_min_audio_ms=args.partial_min_audio_ms,
        first_utterance_id=args.first_utterance_id,
        language=args.language,
        barge_in_mode=args.barge_in,
        admission_open=(args.admission == "open"),
        max_pending=args.max_pending,
        max_utterance_bytes=args.max_utterance_bytes,
    )


def _sha256_file(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            h.update(block)
    return h.hexdigest()


def _summarize(
    wav: WavAudio,
    wav_path: str,
    args: argparse.Namespace,
    events: list[TranscriptEvent],
    results: list[BridgeResult],
    stats: dict[str, Any],
    wall_ms: float,
) -> dict[str, Any]:
    partials = [e for e in events if e.kind == "partial"]
    finals = [e for e in events if e.kind == "final"]
    result_brief = []
    for r in results:
        d = r.to_dict()
        ack = d["ack"] or {}
        ind = d["indication"] or {}
        result_brief.append(
            {
                "event_kind": d["event_kind"],
                "utterance_id": d["utterance_id"],
                "revision": d["revision"],
                "indication_kind": ind.get("kind"),
                "is_final": ind.get("is_final"),
                "seq": ind.get("seq"),
                "ack_kind": ack.get("kind"),
                "ack_reason": ack.get("reason"),
                "round": ack.get("round"),
                "queue_len": ack.get("queue_len"),
                "superseded": ack.get("superseded"),
                "ignored": ack.get("ignored"),
                "cancelled_rounds": ack.get("cancelled_rounds"),
                "status": d["status"],
                "reason": d["reason"],
            }
        )
    return {
        "schema": "hyperreactor.local_audio.run_summary/1",
        "ok": True,
        "source": {
            "id": wav.source_id,
            "sha256": _sha256_file(wav_path),
            "bytes": wav.source_bytes,
            "source_rate_hz": wav.source_rate_hz,
            "source_channels": wav.source_channels,
            "source_frames": wav.source_frames,
            "processed_rate_hz": TARGET_RATE,
            "processed_samples": int(len(wav.samples)),
            "duration_us": wav.duration_us,
            "kind": "wav_file_chunks",
            "paced": bool(args.pace),
            # Caller assertion only. Never infer provenance from the path or
            # claim synthetic/public-domain/microphone status for arbitrary WAVs.
            "provenance": getattr(args, "provenance", None)
            or "caller-supplied WAV; provenance unverified (pass --provenance to assert a label)",
        },
        "run": {
            "asr": args.asr,
            "model": args.model if args.asr == "faster-whisper" else SHERPA_DIR + "/int8",
            "device": args.device,
            "language": args.language,
            "chunk_ms": args.chunk_ms,
            "pace": bool(args.pace),
            "partial_interval_ms": args.partial_interval_ms,
            "partial_min_audio_ms": args.partial_min_audio_ms,
            "ttl_partial_ms": args.ttl_partial_ms,
            "ttl_final_ms": args.ttl_final_ms,
            "max_queue": args.max_queue,
            "max_pending": args.max_pending,
            "admission": args.admission,
            "barge_in_mode": args.barge_in,
            "vad": args.vad,
        },
        "wall_ms": round(wall_ms, 3),
        "event_counts": {"partial": len(partials), "final": len(finals)},
        "result_counts": {
            "submitted": sum(1 for r in results if r.status == "submitted"),
            "host_rejected": sum(1 for r in results if r.status == "host_rejected"),
            "expired": sum(1 for r in results if r.status == "expired"),
            "late_after_final": sum(1 for r in results if r.status == "late_after_final"),
            "stale_revision": sum(1 for r in results if r.status == "stale_revision"),
            "gate_rejected": sum(1 for r in results if r.status == "gate_rejected"),
        },
        "partials": [
            {
                "utterance_id": e.utterance_id,
                "revision": e.revision,
                "text": e.text,
                "confidence": e.confidence,
                "audio_start_us": e.audio_start_us,
                "audio_end_us": e.audio_end_us,
                "created_at_us": e.created_at_us,
                "valid_until_us": e.valid_until_us,
            }
            for e in partials
        ],
        "finals": [
            {
                "utterance_id": e.utterance_id,
                "revision": e.revision,
                "text": e.text,
                "confidence": e.confidence,
                "audio_start_us": e.audio_start_us,
                "audio_end_us": e.audio_end_us,
                "created_at_us": e.created_at_us,
                "valid_until_us": e.valid_until_us,
            }
            for e in finals
        ],
        "results": result_brief,
        "stats": stats,
    }


def run_wav(worker: LocalAudioWorker, wav: WavAudio, chunk_ms: int, pace: bool) -> tuple[list[TranscriptEvent], list[BridgeResult], float]:
    events: list[TranscriptEvent] = []
    results: list[BridgeResult] = []
    started = time.perf_counter()
    for chunk in paced_chunks(wav.samples, sample_rate_hz=TARGET_RATE, chunk_ms=chunk_ms, pace=pace):
        chunk_results = worker.submit_chunk(chunk)
        results.extend(chunk_results)
        events.extend(worker.pipeline.last_events)
    end_results = worker.finish()
    results.extend(end_results)
    events.extend(worker.pipeline.last_events)
    wall_ms = (time.perf_counter() - started) * 1000.0
    return events, results, wall_ms


def _cmd_run_wav(args: argparse.Namespace) -> int:
    worker = _build_worker(args)
    wav_path = args.wav
    wav = read_wav_pcm16(wav_path)
    worker.source = SourceInfo(  # update labels before any event; pipeline holds original
        kind="wav_file_chunks",
        id=wav.source_id,
        sample_rate_hz=TARGET_RATE,
        channels=1,
        clock="monotonic_us",
        paced=bool(args.pace),
    )
    # Pipeline copied the earlier SourceInfo placeholder id; replace both refs.
    worker.pipeline.source = worker.source
    worker.bridge.source = worker.source
    events, results, wall_ms = run_wav(worker, wav, args.chunk_ms, args.pace)
    admission_after_run = None
    if args.admission == "closed":
        # Simulate voice capacity freeing after the utterance finished: all
        # pending merged text is admitted at the next host step.  This is the
        # deterministic demonstration of partial updates merging before a turn.
        worker.host.set_admission(True)
        attempts = worker.host.try_admit_all(int(worker.clock_us()))
        admission_after_run = [
            {"outcome": k, "round": v if k == "started" else None, "reason": v if k != "started" else None}
            for k, v in attempts
        ]
    stats = worker.stats()
    summary = _summarize(wav, wav_path, args, events, results, stats, wall_ms)
    summary["admission_after_run"] = admission_after_run
    summary["dispatched"] = [
        {
            "round": d.round,
            "seq": d.seq,
            "utterance_id": d.utterance_id,
            "text": d.text,
            "confidence": d.confidence,
            "bytes_utf8": len(d.text.encode("utf-8")),
            "original_bytes": d.original_bytes,
            "truncated": d.truncated,
            "at_us": d.at_us,
        }
        for d in worker.host.dispatched
    ]
    if args.jsonl_out:
        with open(args.jsonl_out, "w", encoding="utf-8") as f:
            for event in events:
                record = {"record": "transcript", **event.to_dict()}
                f.write(json.dumps(record, ensure_ascii=False) + "\n")
            for result in results:
                # Bridge log: no transcript text beyond the indication fields
                # needed to correlate; ok for local evidence, never sent to model.
                record = {"record": "bridge", **result.to_dict()}
                f.write(json.dumps(record, ensure_ascii=False) + "\n")
    if args.stats_out:
        Path(args.stats_out).write_text(json.dumps(stats, ensure_ascii=False, indent=2), encoding="utf-8")
    if args.summary_out:
        Path(args.summary_out).write_text(json.dumps(summary, ensure_ascii=False, indent=2), encoding="utf-8")
    print(json.dumps(summary, ensure_ascii=False))
    return 0


def serve_jsonl(
    make_session: Callable[[], LocalAudioWorker],
    lines: Iterable[str],
    emit: Callable[[dict[str, Any]], None],
    *,
    chunk_ms: int = 100,
    pace: bool = False,
) -> int:
    """Serve stats/transcribe/shutdown JSONL with one resident ASR backend.

    make_session must return a fresh LocalAudioWorker sharing the already
    loaded backend. A flushed pipeline/VAD is closed, so every transcribe
    request gets a fresh VAD, pipeline, queue, bridge and host mirror while
    the expensive model backend stays resident. Requests are independent
    transcripts; utterance ids restart from first_utterance_id per request.
    """
    worker = make_session()
    emit({"event": "ready", "schema": "hyperreactor.local_audio.jsonl_worker/1", "stats": worker.stats()})
    for raw_line in lines:
        line = raw_line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
        except json.JSONDecodeError:
            emit({"event": "error", "code": "invalid_json"})
            continue
        if not isinstance(req, dict):
            emit({"event": "error", "code": "invalid_request"})
            continue
        op = req.get("op")
        try:
            if op == "stats":
                emit({"event": "stats", "stats": worker.stats()})
            elif op == "transcribe":
                wav_path = req.get("wav")
                if not wav_path:
                    emit({"event": "error", "code": "wav_required"})
                    continue
                wav = read_wav_pcm16(wav_path)
                request_pace = bool(req.get("pace", pace))
                source = SourceInfo("wav_file_chunks", wav.source_id, TARGET_RATE, 1, "monotonic_us", request_pace)
                session_worker = make_session()
                session_worker.source = source
                session_worker.pipeline.source = source
                session_worker.bridge.source = source
                events, results, wall_ms = run_wav(
                    session_worker, wav, int(req.get("chunk_ms", chunk_ms)), request_pace
                )
                # Only adopt the session after it completed successfully;
                # the next transcribe still constructs another new session.
                worker = session_worker
                response = {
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
                }
                emit(response)
            elif op == "shutdown":
                emit({"event": "bye"})
                break
            else:
                emit({"event": "error", "code": "unknown_op"})
        except AsrError as error:
            emit({"event": "error", **error.to_dict()})
        except Exception as error:
            emit({"event": "error", "code": type(error).__name__, "message": str(error)[:200]})
    return 0


def _cmd_serve_jsonl(args: argparse.Namespace) -> int:
    # One loaded backend for the whole process lifetime; VAD + pipeline etc.
    # are per request and never reuse a flushed instance.
    backend = _build_backend(args)

    def make_session() -> LocalAudioWorker:
        return _build_worker(args, backend=backend)

    def emit(obj: dict[str, Any]) -> None:
        print(json.dumps(obj, ensure_ascii=False), flush=True)

    return serve_jsonl(make_session, sys.stdin, emit, chunk_ms=args.chunk_ms, pace=args.pace)


def _cmd_probe_microphone(args: argparse.Namespace) -> int:
    result = probe_microphone(device=args.device, sample_rate_hz=args.sample_rate, seconds=args.seconds)
    result["note"] = "stats only; raw microphone audio is never saved or returned"
    print(json.dumps(result, ensure_ascii=False))
    return 0


def _cmd_probe_devices(args: argparse.Namespace) -> int:
    try:
        import sounddevice as sd
        devices = []
        for i, d in enumerate(sd.query_devices()):
            devices.append({
                "index": i,
                "name": str(d["name"])[:120],
                "hostapi": int(d["hostapi"]),
                "max_input_channels": int(d["max_input_channels"]),
                "max_output_channels": int(d["max_output_channels"]),
                "default_samplerate_hz": float(d["default_samplerate"]),
            })
        print(json.dumps({"sounddevice_version": sd.__version__, "portaudio": sd.get_portaudio_version(), "count": len(devices), "devices": devices}, ensure_ascii=False))
    except Exception as error:
        print(json.dumps({"error": type(error).__name__, "message": str(error)[:200]}))
    return 0


def _cmd_probe_env(args: argparse.Namespace) -> int:
    import importlib.metadata as md
    versions = {}
    for pkg in ["sherpa-onnx", "onnxruntime", "faster-whisper", "ctranslate2", "sounddevice", "numpy", "av", "psutil"]:
        try:
            versions[pkg] = md.version(pkg)
        except md.PackageNotFoundError:
            versions[pkg] = None
    info: dict[str, Any] = {
        "python": sys.version.split()[0],
        "platform": platform.platform(),
        "machine": platform.machine(),
        "versions": versions,
        "gpu_memory_mib": query_gpu_memory_mib(),
    }
    try:
        info["nvidia_smi_gpus"] = subprocess.check_output(
            ["nvidia-smi", "--query-gpu=name,driver_version,memory.total", "--format=csv,noheader"],
            text=True, timeout=10,
        ).strip().splitlines()
    except Exception:
        info["nvidia_smi_gpus"] = None
    print(json.dumps(info, ensure_ascii=False))
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(prog="python -m local_audio", description="HyperReactor local-audio streaming prototype (independent Python tool)")
    sub = parser.add_subparsers(dest="command", required=True)
    p_run = sub.add_parser("run-wav", help="stream a real WAV in chunks through VAD + ASR + VoiceGate mapping")
    p_run.add_argument("wav")
    _add_worker_args(p_run)
    p_run.add_argument("--jsonl-out", default=None)
    p_run.add_argument("--stats-out", default=None)
    p_run.add_argument("--summary-out", default=None)
    p_run.add_argument("--provenance", default=None,
                       help="caller-asserted provenance label for the summary; not validated against the WAV")
    p_run.set_defaults(func=_cmd_run_wav)

    p_serve = sub.add_parser("serve-jsonl", help="resident JSONL worker: stats/transcribe/shutdown commands on stdin/stdout")
    _add_worker_args(p_serve)
    p_serve.set_defaults(func=_cmd_serve_jsonl)

    p_mic = sub.add_parser("probe-microphone", help="open a real input device briefly and report stats only")
    p_mic.add_argument("--device", type=int, default=None)
    p_mic.add_argument("--sample-rate", type=int, default=TARGET_RATE)
    p_mic.add_argument("--seconds", type=float, default=0.5)
    p_mic.set_defaults(func=_cmd_probe_microphone)

    p_dev = sub.add_parser("probe-devices", help="list sounddevice audio devices")
    p_dev.set_defaults(func=_cmd_probe_devices)

    p_env = sub.add_parser("probe-env", help="report Python/package/GPU environment")
    p_env.set_defaults(func=_cmd_probe_env)
    return parser


def main(argv: Optional[list[str]] = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        return int(args.func(args))
    except AsrError as error:
        print(json.dumps({"event": "error", **error.to_dict()}, ensure_ascii=False))
        return 4
    except Exception as error:
        print(json.dumps({"event": "error", "error": "cli_error", "code": type(error).__name__, "message": str(error)[:240]}), ensure_ascii=False)
        return 4


if __name__ == "__main__":
    raise SystemExit(main())
