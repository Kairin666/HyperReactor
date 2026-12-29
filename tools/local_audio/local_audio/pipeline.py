"""Local audio pipeline: 16 kHz frames -> local VAD -> ASR -> typed events.

The pipeline reads chunked audio samples, feeds 512-sample frames to the VAD,
feeds the VAD's active speech segment growth to an ASR session, emits partial
TranscriptEvents on text revision at a bounded cadence, and emits one final
TranscriptEvent when the VAD finishes a segment.  It also offers a bounded,
priority-aware transcript backlog queue; controls (barge-in) are never queued
behind partials.
"""

from __future__ import annotations

import time
from dataclasses import dataclass
from typing import Any, Callable, Optional, Union

import numpy as np

from .events import BackendInfo, ControlEvent, SourceInfo, TranscriptEvent
from .gate import VoiceGateError

TARGET_RATE = 16000
FRAME_SIZE = 512  # 32 ms at 16 kHz (Silero window)


class QueueFullError(Exception):
    code = "queue_full"


class PipelineClosedError(Exception):
    code = "pipeline_closed"


@dataclass
class _ActiveUtterance:
    utterance_id: int
    start_sample: int
    fed_samples: int = 0
    revision: int = 0
    last_partial_text: str = ""
    last_partial_fed: int = 0
    session: Any = None


class LocalAudioPipeline:
    """Deterministic VAD + streaming-ASR pipeline for chunked local audio.

    backend: object with name/model_label/device/compute_type and
             start_utterance(language=...) returning a session with
             accept(samples), partial() -> AsrHypothesis|None,
             finalize() -> AsrHypothesis|None.
    vad:     SileroVad, EnergyVad or compatible frame VAD.
    source:  SourceInfo describing the real input; audio_start_us and
             audio_end_us are relative to this pipeline's first VAD sample.
    clock_us: monotonic clock callable returning integer microseconds (used
             for created_at_us and valid_until_us).  Injectable for tests.
    """

    def __init__(
        self,
        backend: Any,
        vad: Any,
        source: SourceInfo,
        *,
        clock_us: Optional[Callable[[], int]] = None,
        ttl_partial_us: int = 1_500_000,
        ttl_final_us: int = 10_000_000,
        partial_interval_ms: int = 300,
        partial_min_audio_ms: int = 500,
        first_utterance_id: int = 1001,
        language: Optional[str] = None,
        on_speech_start: Optional[Callable[[int, int], None]] = None,
        max_utterance_ms: int = 20_000,
        backend_info: Optional[BackendInfo] = None,
    ):
        if ttl_partial_us <= 0 or ttl_final_us <= 0:
            raise ValueError("ttl_must_be_positive")
        if first_utterance_id <= 0:
            raise ValueError("invalid_utterance")
        self.backend = backend
        self.vad = vad
        self.source = source
        self._clock_us = clock_us or (lambda: time.monotonic_ns() // 1000)
        self.ttl_partial_us = int(ttl_partial_us)
        self.ttl_final_us = int(ttl_final_us)
        self.partial_interval_samples = max(1, int(TARGET_RATE * partial_interval_ms / 1000))
        self.partial_min_samples = max(1, int(TARGET_RATE * partial_min_audio_ms / 1000))
        self.max_utterance_samples = max(1, int(TARGET_RATE * max_utterance_ms / 1000))
        self.language = language
        self.on_speech_start = on_speech_start
        self.backend_info = backend_info or BackendInfo(
            asr=str(getattr(backend, "name", "unknown")),
            model=str(getattr(backend, "model_label", "unknown")),
            device=str(getattr(backend, "device", "unknown")),
            compute_type=str(getattr(backend, "compute_type", "unknown")),
            vad=str(getattr(vad, "name", "unknown")),
            vad_model=str(getattr(vad, "model_id", "")),
        )
        self._next_utterance_id = int(first_utterance_id)
        self._frame_buffer = np.zeros(0, dtype=np.float32)
        self._active: Optional[_ActiveUtterance] = None
        self._emitted: list[TranscriptEvent] = []
        self._closed = False
        self._flushed = False
        self.chunks_ingested = 0
        self.samples_ingested = 0
        self.samples_processed = 0
        self.frames_processed = 0
        self.utterances_started = 0
        self.utterances_finalized = 0
        self.total_partial_events = 0
        self.total_final_events = 0
        self._last_batch: list[TranscriptEvent] = []
        self.empty_finals = 0
        self.max_utterance_reached = 0
        self._dropped_after_max = 0

    # -- event construction ------------------------------------------------
    def _make_event(self, active: _ActiveUtterance, *, kind: str, hyp: Any) -> TranscriptEvent:
        now = int(self._clock_us())
        text = (hyp.text or "").strip()
        ttl = self.ttl_partial_us if kind == "partial" else self.ttl_final_us
        start_us = active.start_sample * 1_000_000 // TARGET_RATE
        end_us = (active.start_sample + active.fed_samples) * 1_000_000 // TARGET_RATE
        confidence = getattr(hyp, "confidence", None)
        return TranscriptEvent(
            utterance_id=active.utterance_id,
            revision=active.revision,
            kind=kind,
            text=text,
            confidence=confidence,
            audio_start_us=start_us,
            audio_end_us=end_us,
            created_at_us=now,
            valid_until_us=now + ttl,
            source=self.source,
            backend=self.backend_info,
        )

    def _emit(self, event: TranscriptEvent) -> None:
        self._emitted.append(event)
        if event.kind == "partial":
            self.total_partial_events += 1
        else:
            self.total_final_events += 1

    # -- utterance lifecycle ----------------------------------------------
    def _start_utterance(self, start_sample: int) -> None:
        uid = self._next_utterance_id
        self._next_utterance_id += 1
        session = self.backend.start_utterance(language=self.language)
        self._active = _ActiveUtterance(utterance_id=uid, start_sample=int(start_sample), session=session)
        self.utterances_started += 1
        if self.on_speech_start is not None:
            # The owner may submit a barge-in Redirect/Stop here, before the
            # new utterance's first transcript reaches VoiceGate.
            self.on_speech_start(uid, int(start_sample) * 1_000_000 // TARGET_RATE)

    def _feed(self, seg_samples: np.ndarray) -> None:
        active = self._active
        assert active is not None
        available = len(seg_samples)
        if available > self.max_utterance_samples:
            available = self.max_utterance_samples
            self.max_utterance_reached += 1
        if available > active.fed_samples:
            delta = np.asarray(seg_samples[active.fed_samples : available], dtype=np.float32)
            active.session.accept(delta)
            active.fed_samples = available

    def _maybe_partial(self) -> None:
        active = self._active
        if active is None:
            return
        if active.fed_samples < self.partial_min_samples:
            return
        if active.fed_samples - active.last_partial_fed < self.partial_interval_samples:
            return
        active.last_partial_fed = active.fed_samples
        hyp = active.session.partial()
        if hyp is None:
            return
        text = (hyp.text or "").strip()
        if not text or text == active.last_partial_text:
            return
        active.revision += 1
        active.last_partial_text = text
        self._emit(self._make_event(active, kind="partial", hyp=hyp))

    def _finalize_current(self, final_samples: Optional[np.ndarray]) -> None:
        active = self._active
        if active is None:
            return
        if final_samples is not None:
            self._feed(final_samples)
        hyp = active.session.finalize()
        text = (hyp.text or "").strip() if hyp is not None else ""
        if not text and active.last_partial_text:
            # Keep the recognized text if the final decode came back empty.
            hyp = type("_H", (), {"text": active.last_partial_text, "confidence": None})()
            text = active.last_partial_text
        if not text:
            self.empty_finals += 1
            self._active = None
            return
        active.revision += 1
        self._emit(self._make_event(active, kind="final", hyp=hyp))
        self.utterances_finalized += 1
        self._active = None

    def _process_frame(self, frame: np.ndarray) -> None:
        self.frames_processed += 1
        self.samples_processed += len(frame)
        self.vad.accept_frame(frame)
        current = self.vad.current_speech()
        if current is not None:
            seg_start, seg_samples = current
            if self._active is None:
                self._start_utterance(seg_start)
            self._feed(seg_samples)
            self._maybe_partial()
        while True:
            finished = self.vad.pop_finished()
            if finished is None:
                break
            seg_start, seg_samples = finished
            if self._active is None:
                self._start_utterance(seg_start)
            self._finalize_current(seg_samples)

    # -- public input ------------------------------------------------------
    def ingest(self, samples: np.ndarray) -> list[TranscriptEvent]:
        """Consume one audio chunk; returns transcript events emitted by it."""
        if self._closed:
            raise PipelineClosedError("pipeline_closed")
        arr = np.asarray(samples, dtype=np.float32)
        if arr.ndim != 1:
            raise ValueError("audio_must_be_1d")
        if len(arr) == 0:
            return []
        self.chunks_ingested += 1
        self.samples_ingested += int(len(arr))
        self._emitted = []
        if len(self._frame_buffer):
            self._frame_buffer = np.concatenate((self._frame_buffer, arr))
        else:
            self._frame_buffer = arr.copy()
        while len(self._frame_buffer) >= FRAME_SIZE:
            frame = self._frame_buffer[:FRAME_SIZE].copy()
            self._frame_buffer = self._frame_buffer[FRAME_SIZE:]
            self._process_frame(frame)
        self._last_batch = list(self._emitted)
        return list(self._emitted)

    def flush(self) -> list[TranscriptEvent]:
        """Flush residual samples and VAD state; emits the last final event(s)."""
        if self._closed:
            return []
        if self._flushed:
            return []
        self._emitted = []
        if len(self._frame_buffer):
            remaining = self._frame_buffer
            self._frame_buffer = np.zeros(0, dtype=np.float32)
            padded = np.zeros(FRAME_SIZE, dtype=np.float32)
            padded[: len(remaining)] = remaining
            self._process_frame(padded)
        self.vad.flush()
        while True:
            finished = self.vad.pop_finished()
            if finished is None:
                break
            seg_start, seg_samples = finished
            if self._active is None:
                self._start_utterance(seg_start)
            self._finalize_current(seg_samples)
        if self._active is not None:
            current = self.vad.current_speech()
            self._finalize_current(current[1] if current is not None else None)
        self._flushed = True
        self._closed = True
        self._last_batch = list(self._emitted)
        return list(self._emitted)

    @property
    def last_events(self) -> list[TranscriptEvent]:
        return list(self._last_batch)

    def stats(self) -> dict[str, Any]:
        return {
            "chunks_ingested": self.chunks_ingested,
            "samples_ingested": self.samples_ingested,
            "samples_processed": self.samples_processed,
            "frames_processed": self.frames_processed,
            "utterances_started": self.utterances_started,
            "utterances_finalized": self.utterances_finalized,
            "partial_events": self.total_partial_events,
            "final_events": self.total_final_events,
            "empty_finals": self.empty_finals,
            "max_utterance_reached": self.max_utterance_reached,
            "dropped_after_max_utterance_samples": self._dropped_after_max,
            "flush_remainder_samples": int(len(self._frame_buffer)),
            "ttl_partial_us": self.ttl_partial_us,
            "ttl_final_us": self.ttl_final_us,
            "partial_interval_ms": self.partial_interval_samples * 1000.0 / TARGET_RATE,
            "partial_min_audio_ms": self.partial_min_samples * 1000.0 / TARGET_RATE,
        }


class BoundedTranscriptQueue:
    """Bounded backlog with latest-wins partial coalescing and final priority.

    Invariants enforced on every offer (len(queue) <= max_events):
      * A newer partial for the same utterance replaces the queued partial.
      * When full, an incoming partial evicts the oldest queued partial; if
        no partial is queued (all finals) the new partial is refused with
        QueueFullError.
      * Finals are never silently dropped: when full they evict the oldest
        queued partial if one exists, otherwise offered finals raise
        QueueFullError (explicit backpressure).
      * drain(now_us) removes expired events (validity is half-open) and
        returns the remaining events in FIFO order.
    """

    def __init__(self, max_events: int):
        if not isinstance(max_events, int) or isinstance(max_events, bool) or max_events < 1:
            raise ValueError("max_events_must_be_positive_int")
        self.max_events = max_events
        self._items: list[TranscriptEvent] = []
        self._max_len_observed = 0
        self.counters: dict[str, int] = {
            "offered": 0,
            "queued": 0,
            "coalesced_partials": 0,
            "dropped_oldest_partials": 0,
            "evicted_partials_for_final": 0,
            "refused_full": 0,
            "expired_on_drain": 0,
            "drained": 0,
        }

    def __len__(self) -> int:
        return len(self._items)

    def items(self) -> list[TranscriptEvent]:
        return list(self._items)

    def _note_observed_len(self) -> None:
        if len(self._items) > self._max_len_observed:
            self._max_len_observed = len(self._items)

    def _oldest_partial_index(self) -> Optional[int]:
        for i, item in enumerate(self._items):
            if item.kind == "partial":
                return i
        return None

    def offer(self, event: TranscriptEvent) -> str:
        if not isinstance(event, TranscriptEvent):
            raise TypeError("BoundedTranscriptQueue accepts TranscriptEvent only")
        self.counters["offered"] += 1
        if event.kind == "partial":
            for i, item in enumerate(self._items):
                if item.kind == "partial" and item.utterance_id == event.utterance_id:
                    self._items[i] = event
                    self.counters["coalesced_partials"] += 1
                    self._note_observed_len()
                    return "coalesced_partial"
            if len(self._items) < self.max_events:
                self._items.append(event)
                self.counters["queued"] += 1
                self._note_observed_len()
                return "queued"
            idx = self._oldest_partial_index()
            if idx is None:
                self.counters["refused_full"] += 1
                raise QueueFullError("queue_full")
            del self._items[idx]
            self.counters["dropped_oldest_partials"] += 1
            self._items.append(event)
            self.counters["queued"] += 1
            self._note_observed_len()
            return "queued_evicting_oldest_partial"
        # final events have priority over queued partials
        if len(self._items) < self.max_events:
            self._items.append(event)
            self.counters["queued"] += 1
            self._note_observed_len()
            return "queued"
        idx = self._oldest_partial_index()
        if idx is None:
            self.counters["refused_full"] += 1
            raise QueueFullError("queue_full")
        del self._items[idx]
        self.counters["evicted_partials_for_final"] += 1
        self._items.append(event)
        self.counters["queued"] += 1
        self._note_observed_len()
        return "queued_evicting_partial_for_final"

    def drain(self, now_us: int) -> list[TranscriptEvent]:
        valid: list[TranscriptEvent] = []
        for item in self._items:
            if item.is_expired(now_us):
                self.counters["expired_on_drain"] += 1
            else:
                valid.append(item)
        self._items = []
        self.counters["drained"] += len(valid)
        return valid

    def stats(self) -> dict[str, Any]:
        return {
            "max_events": self.max_events,
            "current_len": len(self._items),
            # Actual high-water mark of len(queue) since construction; 0 when
            # nothing was ever queued, never the capacity unless reached.
            "max_len_observed": self._max_len_observed,
            "counters": dict(self.counters),
        }
