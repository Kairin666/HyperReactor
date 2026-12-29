"""Shared test helpers: manual clock, deterministic fake ASR, synthetic audio."""

from __future__ import annotations

from dataclasses import dataclass
from typing import Any, Optional

import numpy as np

from local_audio import (
    BackendInfo,
    EnergyVad,
    LocalAudioWorker,
    SourceInfo,
    TranscriptEvent,
)

SR = 16000


class ManualClock:
    def __init__(self, now_us: int = 1_000_000):
        self.now_us = int(now_us)

    def __call__(self) -> int:
        return self.now_us

    def advance(self, us: int) -> int:
        self.now_us += int(us)
        return self.now_us


@dataclass
class _Hyp:
    text: str
    confidence: Optional[float] = 0.5


class LengthBackend:
    """Deterministic fake ASR: text depends on accumulated seconds only."""

    name = "fake-length-asr"
    model_label = "unit-test-length-scripted"
    device = "test"
    compute_type = "scripted"

    def __init__(self, final_prefix: str = "final"):
        self.final_prefix = final_prefix
        self.partial_calls = 0
        self.final_calls = 0
        self.utterance_count = 0
        self.last_partial_seconds: list[float] = []

    def start_utterance(self, language: Optional[str] = None) -> "_LengthSession":
        self.utterance_count += 1
        return _LengthSession(self)

    def stats(self) -> dict[str, Any]:
        return {
            "schema": "hyperreactor.local_audio.worker_stats/1",
            "backend": self.name,
            "model": self.model_label,
            "device": "test",
            "compute_type": "scripted",
            "device_policy": "fake_for_unit_tests",
            "gpu_budget_mib": None,
            "gpu_required_min_mib": None,
            "gpu_preflight": {"gpu_checked": False},
            "vram": {"applicable": False, "reason": "fake"},
            "load_ms": 0.0,
            "latency_ms": {"partial": {"count": self.partial_calls}, "final": {"count": self.final_calls}},
            "process": {"pid": 0},
            "versions": {},
        }


class _LengthSession:
    def __init__(self, backend: LengthBackend):
        self.backend = backend
        self._chunks: list[np.ndarray] = []
        self._n = 0

    def accept(self, samples: np.ndarray) -> None:
        arr = np.asarray(samples, dtype=np.float32)
        self._chunks.append(arr)
        self._n += len(arr)

    @property
    def seconds(self) -> float:
        return self._n / SR

    def partial(self) -> _Hyp:
        self.backend.partial_calls += 1
        seconds = round(self.seconds, 1)
        self.backend.last_partial_seconds.append(self.seconds)
        return _Hyp(text=f"heard {seconds:.1f} seconds", confidence=0.5)

    def finalize(self) -> _Hyp:
        self.backend.final_calls += 1
        return _Hyp(text=f"{self.backend.final_prefix} {self.seconds:.2f} seconds", confidence=0.75)


def tone(duration_ms: int, *, amplitude: float = 0.25, frequency: float = 440.0, sample_rate: int = SR) -> np.ndarray:
    n = int(sample_rate * duration_ms / 1000)
    t = np.arange(n, dtype=np.float32) / sample_rate
    return (amplitude * np.sin(2 * np.pi * frequency * t)).astype(np.float32)


def silence(duration_ms: int, *, sample_rate: int = SR) -> np.ndarray:
    return np.zeros(int(sample_rate * duration_ms / 1000), dtype=np.float32)


def two_turn_audio(first_ms: int = 800, gap_ms: int = 600, second_ms: int = 800) -> np.ndarray:
    return np.concatenate([tone(first_ms), silence(gap_ms), tone(second_ms, frequency=660.0), silence(gap_ms)])


def make_worker(
    clock: ManualClock,
    *,
    backend: Optional[Any] = None,
    **kwargs: Any,
) -> LocalAudioWorker:
    backend = backend or LengthBackend()
    vad = EnergyVad(threshold_rms=0.02, min_speech_ms=64, silence_hangover_ms=256, pre_roll_ms=64)
    source = SourceInfo("synthetic", "unit-test-synthetic", SR, 1, "monotonic_us", False)
    options: dict[str, Any] = {
        "clock_us": clock,
        "ttl_partial_us": 5_000_000,
        "ttl_final_us": 10_000_000,
        "partial_interval_ms": 200,
        "partial_min_audio_ms": 200,
        "max_queue": 8,
        "max_pending": 8,
    }
    options.update(kwargs)
    return LocalAudioWorker(backend, vad, source, **options)


def feed(worker: LocalAudioWorker, samples: np.ndarray, chunk_size: int = 1600) -> list[Any]:
    results: list[Any] = []
    for start in range(0, len(samples), chunk_size):
        results.extend(worker.submit_chunk(samples[start : start + chunk_size]))
    return results


def finish(worker: LocalAudioWorker) -> list[Any]:
    return worker.finish()


def make_event(
    kind: str = "final",
    *,
    utterance_id: int = 42,
    revision: int = 1,
    text: str = "hello world",
    confidence: Optional[float] = 0.9,
    created_at_us: int = 1_000_000,
    valid_until_us: Optional[int] = None,
    ttl_us: int = 2_000_000,
    source: Optional[SourceInfo] = None,
    backend: Optional[BackendInfo] = None,
) -> TranscriptEvent:
    return TranscriptEvent(
        utterance_id=utterance_id,
        revision=revision,
        kind=kind,
        text=text,
        confidence=confidence,
        audio_start_us=0,
        audio_end_us=500_000,
        created_at_us=created_at_us,
        valid_until_us=(created_at_us + ttl_us) if valid_until_us is None else valid_until_us,
        source=source or SourceInfo("synthetic", "unit-test", SR, 1),
        backend=backend or BackendInfo("fake", "unit-test", "test", "scripted", "none", ""),
    )
