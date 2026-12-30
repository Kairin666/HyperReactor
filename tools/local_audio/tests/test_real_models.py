"""Optional real-model evidence tests (external cache, not run by core CI).

Run explicitly after preparing the cache described in tools/local_audio/README.md:

  HR_LOCAL_AUDIO_CACHE=... HR_AUDIO_CUDA_LIBS_DIR=... \
    python -m pytest -q tools/local_audio/tests/test_real_models.py

Tests skip unless the external cache/models/fixtures are present.  No real
microphone audio or model binaries are stored in this repository.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
from pathlib import Path

import numpy as np
import pytest

from local_audio import (
    AsrUnavailable,
    FasterWhisperBackend,
    GpuBudgetExceeded,
    LocalAudioWorker,
    SherpaOnlineBackend,
    SileroVad,
    SourceInfo,
    check_gpu_budget,
    paced_chunks,
    read_wav_pcm16,
)
from local_audio.cli import SHERPA_DIR

CACHE = os.environ.get("HR_LOCAL_AUDIO_CACHE")
CUDA_LIBS = os.environ.get("HR_AUDIO_CUDA_LIBS_DIR")
SR = 16000


def _require_cache() -> Path:
    if not CACHE:
        pytest.skip("HR_LOCAL_AUDIO_CACHE not set")
    p = Path(CACHE)
    if not p.is_dir():
        pytest.skip("HR_LOCAL_AUDIO_CACHE directory not present")
    return p


def _norm(text: str) -> str:
    return " ".join(text.lower().replace(".", " ").replace(",", " ").split())


def normalize_speech(text: str) -> str:
    return _norm(text)


def _sapi_en_sample(cache: Path) -> Path:
    p = cache / "audio" / "sapi-en-open-settings.wav"
    if not p.is_file():
        pytest.skip("synthetic SAPI sample not generated in cache")
    return p


def _collect(worker: LocalAudioWorker, wav, chunk_ms: int = 100):
    events = []
    results = []
    for chunk in paced_chunks(wav.samples, sample_rate_hz=SR, chunk_ms=chunk_ms, pace=False):
        results.extend(worker.submit_chunk(chunk))
        events.extend(worker.pipeline.last_events)
    results.extend(worker.finish())
    events.extend(worker.pipeline.last_events)
    return events, results


def test_gpu_budget_refusal_is_typed_and_never_falls_back_to_cpu():
    with pytest.raises(GpuBudgetExceeded) as info:
        check_gpu_budget("tiny", 64)
    assert info.value.code == "budget_below_required"
    assert info.value.details["required_min_mib"] == 512
    assert info.value.details["gpu_budget_mib"] == 64
    with pytest.raises(GpuBudgetExceeded) as info2:
        check_gpu_budget("tiny", None)
    assert info2.value.code == "gpu_budget_required"

    # Constructor-level refusal happens before any model or CUDA library load.
    with pytest.raises(GpuBudgetExceeded) as info3:
        FasterWhisperBackend("tiny", device="cuda", gpu_budget_mib=64, download_root="/nonexistent")
    assert info3.value.code == "budget_below_required"
    assert not hasattr(info3.value, "ack")
    # CPU is a separate explicit request, never an automatic retry.
    with pytest.raises(Exception):
        FasterWhisperBackend("tiny", device="auto")


def test_sherpa_cuda_request_is_explicitly_unavailable_not_cpu_fallback():
    with pytest.raises(AsrUnavailable) as info:
        SherpaOnlineBackend("/nonexistent-model-dir", device="cuda")
    assert info.value.code == "gpu_backend_unavailable"
    assert info.value.details["supported_devices"] == ["cpu"]
    # It fails before checking model files, so this is the device policy refusing.
    assert "requested_device" in info.value.details


@pytest.mark.skipif(not CUDA_LIBS or not os.path.isdir(CUDA_LIBS or ""), reason="HR_AUDIO_CUDA_LIBS_DIR not set")
def test_real_gpu_faster_whisper_partial_revision_merge_and_budget_stats():
    cache = _require_cache()
    silero = cache / "models" / "silero" / "silero_vad.onnx"
    download_root = cache / "models" / "faster-whisper"
    if not silero.is_file() or not (download_root / "models--Systran--faster-whisper-tiny").is_dir():
        pytest.skip("real models not present in external cache")
    wav_path = _sapi_en_sample(cache)
    backend = FasterWhisperBackend(
        "tiny",
        device="cuda",
        gpu_budget_mib=3072,
        download_root=str(download_root),
        cuda_libs_dir=CUDA_LIBS,
        language="en",
        local_files_only=True,
    )
    assert backend.device == "cuda" and backend.compute_type == "float16"
    vad = SileroVad(str(silero))
    worker = LocalAudioWorker(
        backend,
        vad,
        SourceInfo("wav_file_chunks", "sapi-en-open-settings.wav", SR, 1, "monotonic_us", False),
        admission_open=False,
        max_pending=2,
        ttl_partial_us=1_500_000,
        ttl_final_us=10_000_000,
        partial_interval_ms=300,
        partial_min_audio_ms=500,
        language="en",
    )
    wav = read_wav_pcm16(wav_path)
    events, results = _collect(worker, wav)
    partials = [e for e in events if e.kind == "partial"]
    finals = [e for e in events if e.kind == "final"]
    assert len(partials) >= 4, "GPU re-decoding revises the partial text as speech grows"
    assert len({e.text for e in partials}) >= 3, "partial hypotheses genuinely revise"
    assert len(finals) == 1 and finals[0].is_final
    assert final_clean(finals[0].text) == "please open the settings and check the network status"
    assert " ".join(p.text.lower() for p in partials).find("please open") >= 0
    assert [p.revision for p in partials] == list(range(1, len(partials) + 1))
    assert finals[0].revision == len(partials) + 1
    assert [r.ack.kind for r in results[: len(partials)]] == ["Queued"] + ["Updated"] * (len(partials) - 1)
    assert results[-1].ack.kind == "Finalized" and results[-1].ack.queue_len == 1
    assert worker.host.dispatched == []
    # release simulated voice capacity: one turn receives the final merged text
    worker.host.set_admission(True)
    assert worker.host.try_admit_front(int(worker.clock_us())) == ("started", 1)
    assert worker.host.dispatched[0].text == finals[0].text
    assert worker.host.events_named("voice.query.finalized")
    stats = worker.stats()
    assert stats["device"] == "cuda" and stats["device_policy"] == "explicit_selection_no_fallback"
    assert stats["gpu_budget_mib"] == 3072 and stats["gpu_required_min_mib"] == 512
    assert stats["gpu_preflight"]["gpu_checked"] is True
    assert stats["vram"]["applicable"] is True
    assert stats["vram"]["delta_load_mib"] is not None and stats["vram"]["delta_load_mib"] > 0
    assert stats["vram"]["delta_peak_observed_mib"] is not None
    assert stats["latency_ms"]["partial"]["count"] >= len(partials)
    assert stats["latency_ms"]["final"]["count"] >= 1
    assert stats["latency_ms"]["partial"]["p50_ms"] is not None
    assert stats["process"]["rss_mib"] > 0
    assert stats["queue"]["current_len"] == 0
    # stats() is a JSON-serialisable snapshot suitable for a resident worker
    import json
    json.dumps(stats)


def final_clean(text: str) -> str:
    return _norm(text)


@pytest.mark.skipif(not CACHE, reason="HR_LOCAL_AUDIO_CACHE not set")
def test_real_sherpa_cpu_streaming_partials_and_final_exact_tts():
    cache = _require_cache()
    model_dir = cache / "models" / "sherpa" / SHERPA_DIR
    if not (model_dir / "tokens.txt").is_file():
        pytest.skip("sherpa model not present in external cache")
    wav_path = _sapi_en_sample(cache)
    backend = SherpaOnlineBackend(str(model_dir), device="cpu", num_threads=2)
    assert backend.device == "cpu"
    vad = SileroVad(str(cache / "models" / "silero" / "silero_vad.onnx"))
    worker = LocalAudioWorker(
        backend,
        vad,
        SourceInfo("wav_file_chunks", "sapi-en-open-settings.wav", SR, 1, "monotonic_us", False),
        admission_open=False,
        max_pending=2,
        ttl_partial_us=1_500_000,
        ttl_final_us=10_000_000,
        partial_interval_ms=300,
        partial_min_audio_ms=300,
        language="en",
    )
    wav = read_wav_pcm16(wav_path)
    events, results = _collect(worker, wav)
    partials = [e for e in events if e.kind == "partial"]
    finals = [e for e in events if e.kind == "final"]
    assert len(partials) >= 5 and len({p.text for p in partials}) >= 4
    assert len(finals) == 1
    assert final_clean(finals[0].text) == "please open the settings and check the network status"
    assert [p.revision for p in partials] == list(range(1, len(partials) + 1))
    assert results[-1].ack.kind == "Finalized"
    worker.host.set_admission(True)
    assert worker.host.try_admit_front(int(worker.clock_us())) == ("started", 1)
    assert worker.host.dispatched[0].text == finals[0].text
    stats = worker.stats()
    assert stats["device"] == "cpu" and stats["device_policy"] == "explicit_selection_no_fallback"
    assert stats["vram"]["applicable"] is False and stats["vram"]["reason"] == "explicit_cpu"
    assert stats["gpu_budget_mib"] is None
    assert stats["latency_ms"]["partial"]["count"] >= len(partials)
    assert stats["latency_ms"]["final"]["count"] >= 1


@pytest.mark.skipif(not CACHE, reason="HR_LOCAL_AUDIO_CACHE not set")
def test_real_sherpa_cuda_constructor_refusal_with_real_files():
    cache = _require_cache()
    model_dir = cache / "models" / "sherpa" / SHERPA_DIR
    if not (model_dir / "tokens.txt").is_file():
        pytest.skip("sherpa model not present in external cache")
    with pytest.raises(AsrUnavailable) as info:
        SherpaOnlineBackend(str(model_dir), device="cuda")
    assert info.value.code == "gpu_backend_unavailable"

@pytest.mark.skipif(not CACHE, reason="HR_LOCAL_AUDIO_CACHE not set")
def test_real_serve_jsonl_two_transcribes_same_resident_sherpa_backend():
    """Real CLI subprocess: same serve-jsonl, two transcribe requests, same result.

    This is the regression test for PipelineClosedError on the second request:
    the prefix backend stays loaded, each request gets a fresh VAD/pipeline/
    queue/bridge/host, and both responses must be successful and consistent.
    """
    cache = _require_cache()
    model_dir = cache / "models" / "sherpa" / SHERPA_DIR
    if not (model_dir / "tokens.txt").is_file():
        pytest.skip("sherpa model not present in external cache")
    wav_path = _sapi_en_sample(cache)
    tool_dir = Path(__file__).resolve().parents[1]
    cmd = [
        sys.executable, "-m", "local_audio", "serve-jsonl",
        "--asr", "sherpa", "--device", "cpu", "--cache-dir", str(cache),
        "--language", "en", "--admission", "closed",
        "--partial-interval-ms", "300", "--partial-min-audio-ms", "300",
    ]
    transcribe = json.dumps({"op": "transcribe", "wav": str(wav_path), "chunk_ms": 100})
    payload = transcribe + "\n" + transcribe + "\n" + json.dumps({"op": "shutdown"}) + "\n"
    env = dict(os.environ)
    env["PYTHONIOENCODING"] = "utf-8"
    proc = subprocess.run(
        cmd, input=payload, cwd=str(tool_dir), env=env,
        capture_output=True, text=True, encoding="utf-8", timeout=120,
    )
    assert proc.returncode == 0, (proc.returncode, proc.stderr[-1500:], proc.stdout[-1500:])
    records = [json.loads(line) for line in proc.stdout.splitlines() if line.strip()]
    assert [r["event"] for r in records] == ["ready", "transcribe_result", "transcribe_result", "bye"]
    ready, first, second = records[0], records[1], records[2]
    # One resident backend, not a reload per request: same load time, same pid.
    assert ready["stats"]["asr"] == "sherpa-onnx" and ready["stats"]["device"] == "cpu"
    assert first["stats"]["load_ms"] == ready["stats"]["load_ms"] == second["stats"]["load_ms"]
    assert first["stats"]["process"]["pid"] == second["stats"]["process"]["pid"] == ready["stats"]["process"]["pid"]
    # The first transcribe was actually finished/flushed, then the second ran.
    assert first["stats"]["pipeline"]["final_events"] == 1
    assert second["stats"]["pipeline"]["final_events"] == 1
    assert first["event_counts"] == second["event_counts"] == {"partial": 8, "final": 1}
    assert first["finals"] == second["finals"] and len(first["finals"]) == 1
    assert _norm(first["finals"][0]["text"]) == "please open the settings and check the network status"
    assert first["acks"] == second["acks"]
    assert [a["ack_kind"] for a in first["acks"]][0] == "Queued"
    assert [a["ack_kind"] for a in first["acks"]][-1] == "Finalized"
    # Backend latency counters accumulate across the two requests (resident model).
    assert second["stats"]["backend_snapshot"]["latency_ms"]["final"]["count"] >= 2


@pytest.mark.skipif(not CUDA_LIBS or not os.path.isdir(CUDA_LIBS or ""), reason="HR_AUDIO_CUDA_LIBS_DIR not set")
def test_real_gpu_serve_jsonl_two_transcribes_reuse_resident_model():
    """The observed second-request defect on the real CLI + faster-whisper CUDA.

    One long-lived serve-jsonl subprocess keeps its loaded model/VRAM across
    two complete transcribe requests; both must succeed with equal results.
    """
    cache = _require_cache()
    silero = cache / "models" / "silero" / "silero_vad.onnx"
    download_root = cache / "models" / "faster-whisper"
    if not silero.is_file() or not (download_root / "models--Systran--faster-whisper-tiny").is_dir():
        pytest.skip("real GPU models not present in external cache")
    wav_path = _sapi_en_sample(cache)
    tool_dir = Path(__file__).resolve().parents[1]
    cmd = [
        sys.executable, "-m", "local_audio", "serve-jsonl",
        "--asr", "faster-whisper", "--device", "cuda", "--model", "tiny",
        "--gpu-budget-mib", "3072", "--cache-dir", str(cache),
        "--cuda-libs-dir", CUDA_LIBS, "--language", "en",
        "--admission", "closed", "--partial-interval-ms", "300",
        "--partial-min-audio-ms", "500", "--local-files-only",
    ]
    transcribe = json.dumps({"op": "transcribe", "wav": str(wav_path), "chunk_ms": 100})
    payload = transcribe + "\n" + transcribe + "\n" + json.dumps({"op": "shutdown"}) + "\n"
    env = dict(os.environ)
    env["PYTHONIOENCODING"] = "utf-8"
    env["HR_AUDIO_CUDA_LIBS_DIR"] = CUDA_LIBS
    proc = subprocess.run(
        cmd, input=payload, cwd=str(tool_dir), env=env,
        capture_output=True, text=True, encoding="utf-8", timeout=180,
    )
    assert proc.returncode == 0, (proc.returncode, proc.stderr[-1500:], proc.stdout[-1500:])
    records = [json.loads(line) for line in proc.stdout.splitlines() if line.strip()]
    assert [r["event"] for r in records] == ["ready", "transcribe_result", "transcribe_result", "bye"]
    ready, first, second = records[0], records[1], records[2]
    assert ready["stats"]["asr"] == "faster-whisper" and ready["stats"]["device"] == "cuda"
    assert ready["stats"]["device_policy"] == "explicit_selection_no_fallback"
    assert ready["stats"]["gpu_budget_mib"] == 3072
    assert first["stats"]["load_ms"] == ready["stats"]["load_ms"] == second["stats"]["load_ms"]
    assert first["stats"]["process"]["pid"] == second["stats"]["process"]["pid"] == ready["stats"]["process"]["pid"]
    assert first["stats"]["pipeline"]["final_events"] == 1
    assert second["stats"]["pipeline"]["final_events"] == 1
    assert first["event_counts"] == second["event_counts"]
    assert first["event_counts"]["partial"] >= 4 and first["event_counts"]["final"] == 1
    assert first["finals"] == second["finals"] and len(first["finals"]) == 1
    assert _norm(first["finals"][0]["text"]) == "please open the settings and check the network status"
    assert first["acks"] == second["acks"]
    assert first["acks"][0]["ack_kind"] == "Queued" and first["acks"][-1]["ack_kind"] == "Finalized"
    # Same resident backend accumulates latency counters; VRAM must not double.
    assert second["stats"]["backend_snapshot"]["latency_ms"]["final"]["count"] >= 2
    first_vram = first["stats"]["vram"]
    second_vram = second["stats"]["vram"]
    assert first_vram["applicable"] is True and first_vram["delta_load_mib"] > 0
    assert second_vram["delta_load_mib"] == first_vram["delta_load_mib"]
    assert second_vram["delta_peak_observed_mib"] is not None
    assert second_vram["delta_peak_observed_mib"] <= 3072


@pytest.mark.skipif(not CACHE, reason="HR_LOCAL_AUDIO_CACHE not set")
def test_real_sherpa_cpu_run_microphone_fake_sounddevice_synthetic_tts_to_final(
    monkeypatch, tmp_path, capsys
):
    """Real Silero VAD + real sherpa CPU backend, fed by a fake sounddevice module.

    The injected float PCM is the synthetic SAPI TTS sample (same hash as the
    manifest), not a physical microphone; provenance says so explicitly. The
    full CLI path run-microphone -> microphone_chunks -> LocalAudioWorker -> VAD/ASR
    /gate -> summary/JSONL/stats files is exercised without opening real hardware.
    """
    cache = _require_cache()
    model_dir = cache / "models" / "sherpa" / SHERPA_DIR
    silero = cache / "models" / "silero" / "silero_vad.onnx"
    if not (model_dir / "tokens.txt").is_file() or not silero.is_file():
        pytest.skip("real models not present in external cache")
    from fake_microphone import fake_sounddevice
    from local_audio import cli

    wav = read_wav_pcm16(_sapi_en_sample(cache))
    audio = np.asarray(wav.samples, dtype=np.float32)
    fake = fake_sounddevice(pcm=audio)
    monkeypatch.setitem(sys.modules, "sounddevice", fake)
    monkeypatch.chdir(tmp_path)
    seconds = len(audio) / SR
    assert seconds == 3.535 and len(audio) == 56560
    jsonl_path = tmp_path / "events.jsonl"
    stats_path = tmp_path / "stats.json"
    summary_path = tmp_path / "summary.json"
    provenance = "synthetic SAPI TTS float PCM injected via fake sounddevice InputStream (not a physical microphone)"
    rc = cli.main([
        "run-microphone", "--asr", "sherpa", "--device", "cpu", "--cache-dir", str(cache),
        "--language", "en", "--admission", "closed", "--partial-interval-ms", "300",
        "--partial-min-audio-ms", "300", "--seconds", str(seconds), "--chunk-ms", "100",
        "--jsonl-out", str(jsonl_path), "--stats-out", str(stats_path),
        "--summary-out", str(summary_path), "--provenance", provenance,
    ])
    captured = capsys.readouterr()
    assert rc == 0, (captured.out[-1500:], captured.err[-1500:])
    summary = json.loads(captured.out)
    source = summary["source"]
    assert source["kind"] == "microphone_chunks" and source["id"] == "microphone:default"
    assert source["device"] is None and source["raw_audio_saved"] is False
    assert "sha256" not in source and "bytes" not in source
    assert source["source_frames"] == source["processed_samples"] == len(audio)
    assert source["source_rate_hz"] == source["processed_rate_hz"] == SR
    assert source["source_channels"] == 1
    assert source["duration_us"] == 3_535_000
    assert source["chunks"] == (len(audio) + 1599) // 1600 == 36
    assert source["requested_seconds"] == pytest.approx(seconds)
    assert source["capture_seconds"] == pytest.approx(seconds, abs=1e-4)
    assert source["provenance"] == provenance
    run = summary["run"]
    assert run["asr"] == "sherpa" and run["device"] == "cpu"
    assert run["seconds"] == pytest.approx(seconds) and run["pace"] is False
    assert run["input"] == "sounddevice.InputStream microphone_chunks"
    assert summary["event_counts"]["final"] == 1 and summary["event_counts"]["partial"] >= 4
    assert len(summary["finals"]) == 1
    assert _norm(summary["finals"][0]["text"]) == "please open the settings and check the network status"
    assert summary["results"][0]["ack_kind"] == "Queued"
    assert summary["results"][-1]["ack_kind"] == "Finalized"
    assert summary["admission_after_run"] == [{"outcome": "started", "round": 1, "reason": None}]
    assert len(summary["dispatched"]) == 1
    assert summary["dispatched"][0]["text"] == summary["finals"][0]["text"]
    stats = summary["stats"]
    assert stats["asr"] == "sherpa-onnx" and stats["device"] == "cpu"
    assert stats["vram"]["applicable"] is False and stats["vram"]["reason"] == "explicit_cpu"
    assert stats["pipeline"]["samples_ingested"] == len(audio)
    assert stats["pipeline"]["final_events"] == 1 and stats["pipeline"]["partial_events"] == summary["event_counts"]["partial"]
    assert stats["queue"]["max_len_observed"] == 1 and stats["queue"]["current_len"] == 0
    assert stats["host"]["expired_pending"] == 0
    assert stats["source"]["kind"] == "microphone_chunks"
    assert stats["process"]["rss_mib"] > 0
    # Only requested event/stats/summary files exist; no raw sample file.
    assert {p.name for p in tmp_path.iterdir()} == {"events.jsonl", "stats.json", "summary.json"}
    assert json.loads(summary_path.read_text(encoding="utf-8")) == summary
    assert json.loads(stats_path.read_text(encoding="utf-8")) == stats
    records = [json.loads(line) for line in jsonl_path.read_text(encoding="utf-8").splitlines() if line.strip()]
    assert records and {r["record"] for r in records} <= {"transcript", "bridge"}
    transcripts = [r for r in records if r["record"] == "transcript"]
    assert len(transcripts) == len(summary["partials"]) + len(summary["finals"])
    assert all(r["source"]["kind"] == "microphone_chunks" for r in transcripts)
    assert all(r["source"]["paced"] is False and r["source"]["id"] == "microphone:default" for r in transcripts)
    assert all("samples" not in r and "pcm" not in r for r in transcripts)
    assert fake.cursor == len(audio) and fake.exited == 1 and fake.streams[0].closed is True
    assert sum(fake.read_requests) == len(audio) and len(fake.read_requests) == 36
    assert fake.read_requests[-1] == 560
    assert fake.input_calls[0] == {"device": None, "samplerate": 16000, "channels": 1, "dtype": "float32", "blocksize": 1600}
