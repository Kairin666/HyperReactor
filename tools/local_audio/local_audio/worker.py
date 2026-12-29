"""Resident local-audio worker: pipeline + bounded queue + VoiceGate bridge.

LocalAudioWorker is the integration point used by tests and the CLI.  It
owns one loaded ASR backend (hot from construction), one streaming VAD, an
admission-visible host voice mirror and the bounded transcript backlog.
stats() is a JSON-serialisable snapshot (VRAM/RSS/CPU/latency) suitable for
co-residency runs with other workers; GPU refusal happens at backend creation
via GpuBudgetExceeded before loading.
"""

from __future__ import annotations

import time
from typing import Any, Callable, Optional

import numpy as np

from .bridge import BridgeResult, VoiceBridge
from .events import SourceInfo, TranscriptEvent
from .gate import VoiceGateMirror, VoiceHostMirror
from .pipeline import BoundedTranscriptQueue, LocalAudioPipeline, QueueFullError


class LocalAudioWorker:
    def __init__(
        self,
        backend: Any,
        vad: Any,
        source: SourceInfo,
        *,
        clock_us: Optional[Callable[[], int]] = None,
        bridge: Optional[VoiceBridge] = None,
        host: Optional[VoiceHostMirror] = None,
        max_queue: int = 64,
        ttl_partial_us: int = 1_500_000,
        ttl_final_us: int = 10_000_000,
        partial_interval_ms: int = 300,
        partial_min_audio_ms: int = 500,
        first_utterance_id: int = 1001,
        language: Optional[str] = None,
        barge_in_mode: str = "none",
        auto_drain: bool = True,
        max_pending: int = 8,
        max_utterance_bytes: int = 8192,
        admission_open: bool = True,
        enabled: bool = True,
        rights: Optional[list[str]] = None,
    ):
        if barge_in_mode not in ("none", "redirect", "stop"):
            raise ValueError("barge_in_mode must be none, redirect or stop")
        self.backend = backend
        self.vad = vad
        self.source = source
        self.clock_us = clock_us or (lambda: time.monotonic_ns() // 1000)
        self.barge_in_mode = barge_in_mode
        self.auto_drain = bool(auto_drain)
        self.host = host or VoiceHostMirror(
            enabled=enabled,
            max_pending=max_pending,
            max_utterance_bytes=max_utterance_bytes,
            admission_open=admission_open,
            rights=rights,
        )
        self.gate = VoiceGateMirror()
        self.bridge = bridge or VoiceBridge(
            self.gate,
            self.host,
            self.clock_us,
            source=source,
            control_ttl_us=ttl_final_us,
        )
        self.queue = BoundedTranscriptQueue(max_queue)
        self.barge_in_events: list[BridgeResult] = []
        self._pending_control_results: list[BridgeResult] = []
        self.queue_refusals = 0
        self._started_at = time.monotonic()
        self.pipeline = LocalAudioPipeline(
            backend,
            vad,
            source,
            clock_us=self.clock_us,
            ttl_partial_us=ttl_partial_us,
            ttl_final_us=ttl_final_us,
            partial_interval_ms=partial_interval_ms,
            partial_min_audio_ms=partial_min_audio_ms,
            first_utterance_id=first_utterance_id,
            language=language,
            on_speech_start=self._on_speech_start,
        )

    # -- barge-in at VAD speech onset -------------------------------------
    def _on_speech_start(self, utterance_id: int, audio_start_us: int) -> None:
        if self.barge_in_mode == "none":
            return
        now = int(self.clock_us())
        # Stale queued text is not outstanding voice work; drop it first.
        self.host.expire_pending(now)
        busy = self.host.outstanding_voice_ids()
        if not busy or self.host.estopped is not None:
            return
        if self.barge_in_mode == "redirect":
            event = self.bridge.make_redirect_event(
                utterance_id,
                busy,
                now_us=now,
                reason="new_speech_while_voice_busy",
                source=self.source,
            )
            result = self.bridge.handle(event, now)
            self.barge_in_events.append(result)
            self._pending_control_results.append(result)
        else:
            event = self.bridge.make_stop_event(
                utterance_id,
                now_us=now,
                reason="barge_in_stop",
                source=self.source,
            )
            result = self.bridge.handle(event, now)
            self.barge_in_events.append(result)
            self._pending_control_results.append(result)

    # -- input -------------------------------------------------------------
    def _enqueue(self, event: TranscriptEvent) -> list[BridgeResult]:
        try:
            self.queue.offer(event)
        except QueueFullError:
            self.queue_refusals += 1
            raise
        if self.auto_drain:
            return self.drain()
        return []

    def _take_control_results(self) -> list[BridgeResult]:
        if not self._pending_control_results:
            return []
        out = list(self._pending_control_results)
        self._pending_control_results.clear()
        return out

    def submit_chunk(self, samples: np.ndarray) -> list[BridgeResult]:
        events = self.pipeline.ingest(samples)
        results: list[BridgeResult] = self._take_control_results()
        for event in events:
            results.extend(self._enqueue(event))
        return results

    def finish(self, now_us: Optional[int] = None) -> list[BridgeResult]:
        events = self.pipeline.flush()
        results: list[BridgeResult] = self._take_control_results()
        for event in events:
            results.extend(self._enqueue(event))
        return results

    def drain(self, now_us: Optional[int] = None) -> list[BridgeResult]:
        now = int(self.clock_us() if now_us is None else now_us)
        events = self.queue.drain(now)
        return [self.bridge.handle(event, now) for event in events]

    # -- stats -------------------------------------------------------------
    def stats(self) -> dict[str, Any]:
        backend_stats = self.backend.stats()
        out: dict[str, Any] = {
            "schema": "hyperreactor.local_audio.worker_stats/1",
            "worker": "local-audio-python-prototype",
            "worker_uptime_s": round(time.monotonic() - self._started_at, 3),
            "source": self.source.to_dict(),
            "barge_in_mode": self.barge_in_mode,
            "auto_drain": self.auto_drain,
            "asr": backend_stats.get("backend"),
            "model": backend_stats.get("model"),
            "device": backend_stats.get("device"),
            "compute_type": backend_stats.get("compute_type"),
            "device_policy": backend_stats.get("device_policy", "explicit_selection_no_fallback"),
            "gpu_budget_mib": backend_stats.get("gpu_budget_mib"),
            "gpu_required_min_mib": backend_stats.get("gpu_required_min_mib"),
            "gpu_preflight": backend_stats.get("gpu_preflight"),
            "vram": backend_stats.get("vram"),
            "load_ms": backend_stats.get("load_ms"),
            "latency_ms": backend_stats.get("latency_ms"),
            "process": backend_stats.get("process"),
            "versions": backend_stats.get("versions"),
            "backend_snapshot": backend_stats,
            "pipeline": self.pipeline.stats(),
            "queue": self.queue.stats(),
            "bridge": self.bridge.stats(),
            "host": {
                "enabled": self.host.enabled,
                "estopped": self.host.estopped,
                "pending_ids": self.host.pending_ids(),
                "active_voice_ids": self.host.active_voice_ids(),
                "outstanding_voice_ids": self.host.outstanding_voice_ids(),
                "dispatched_requests": len(self.host.dispatched),
                "rounds": {
                    str(rid): dict(info) for rid, info in self.host.rounds.items()
                },
                "rights": sorted(self.host.rights),
                "max_pending": self.host.state.max_pending,
                "max_utterance_bytes": self.host.state.max_utterance_bytes,
                "expired_pending": self.host.expired_pending,
            },
            "barge_in_events": [r.to_dict() for r in self.barge_in_events],
            "queue_refusals": self.queue_refusals,
        }
        return out
