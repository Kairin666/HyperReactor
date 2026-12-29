"""Optional real-model evidence tests (external cache, not run by core CI).

Run explicitly after preparing the cache described in tools/local_audio/README.md:

  HR_LOCAL_AUDIO_CACHE=... HR_AUDIO_CUDA_LIBS_DIR=... \
    python -m pytest -q tools/local_audio/tests/test_real_models.py

Tests skip unless the external cache/models/fixtures are present.  No real
microphone audio or model binaries are stored in this repository.
"""

from __future__ import annotations

import os
from pathlib import Path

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
