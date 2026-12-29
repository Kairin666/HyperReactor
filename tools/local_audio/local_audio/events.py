"""Structured local-audio transcript and barge-in events.

Every event is a plain, JSON-serialisable value.  The schema is intentionally
local and versioned; it is not a HyperReactor wire format and carries no
authority.  The front end is trusted local code: a transcript is data only.

Schemas: hyperreactor.local_audio.transcript/1 and
hyperreactor.local_audio.control/1.
"""

from __future__ import annotations

from dataclasses import dataclass
from typing import Any, Optional

SCHEMA_TRANSCRIPT = "hyperreactor.local_audio.transcript/1"
SCHEMA_CONTROL = "hyperreactor.local_audio.control/1"
KINDS = ("partial", "final")
CONTROL_KINDS = ("barge_in_redirect", "barge_in_stop")


def _is_int(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool)


def _check_confidence(value: Optional[float]) -> Optional[float]:
    if value is None:
        return None
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise ValueError("invalid_confidence")
    out = float(value)
    if out != out or out in (float("inf"), float("-inf")):
        raise ValueError("invalid_confidence")
    if not 0.0 <= out <= 1.0:
        raise ValueError("invalid_confidence")
    return out


@dataclass(frozen=True)
class SourceInfo:
    """Where samples came from and which clock the microseconds use.

    kind: "wav_file_chunks" (paced or unpaced real WAV replay), "microphone"
    (live capture), or "synthetic" (unit tests).  id is a caller-chosen label,
    never a private absolute path.  clock names the local monotonic timeline.
    """

    kind: str
    id: str
    sample_rate_hz: int
    channels: int
    clock: str = "monotonic_us"
    paced: bool = False

    def to_dict(self) -> dict[str, Any]:
        return {
            "kind": self.kind,
            "id": self.id,
            "sample_rate_hz": int(self.sample_rate_hz),
            "channels": int(self.channels),
            "clock": self.clock,
            "paced": bool(self.paced),
        }


@dataclass(frozen=True)
class BackendInfo:
    """Non-secret provenance for the VAD/ASR that produced an event."""

    asr: str
    model: str
    device: str
    compute_type: str
    vad: str
    vad_model: str = ""

    def to_dict(self) -> dict[str, Any]:
        return {
            "asr": self.asr,
            "model": self.model,
            "device": self.device,
            "compute_type": self.compute_type,
            "vad": self.vad,
            "vad_model": self.vad_model,
        }


@dataclass(frozen=True)
class TranscriptEvent:
    """One partial or final hypothesis for one utterance.

    Timestamps are integer microseconds.  audio_start_us/audio_end_us are
    relative to the start of the local audio stream (the VAD stream timeline);
    created_at_us/valid_until_us are on the local monotonic clock.  The event
    is valid on the half-open interval [created_at_us, valid_until_us).
    revision starts at 1 and is strictly increasing per utterance.
    """

    utterance_id: int
    revision: int
    kind: str
    text: str
    confidence: Optional[float]
    audio_start_us: int
    audio_end_us: int
    created_at_us: int
    valid_until_us: int
    source: SourceInfo
    backend: BackendInfo
    schema: str = SCHEMA_TRANSCRIPT

    def __post_init__(self) -> None:
        if self.schema != SCHEMA_TRANSCRIPT:
            raise ValueError("invalid_schema")
        if not _is_int(self.utterance_id) or self.utterance_id <= 0:
            raise ValueError("invalid_utterance")
        if not _is_int(self.revision) or self.revision < 1:
            raise ValueError("invalid_revision")
        if self.kind not in KINDS:
            raise ValueError("invalid_kind")
        if not isinstance(self.text, str) or not self.text.strip():
            raise ValueError("empty_transcript")
        checked = _check_confidence(self.confidence)
        object.__setattr__(self, "confidence", checked)
        for name in ("audio_start_us", "audio_end_us", "created_at_us", "valid_until_us"):
            value = getattr(self, name)
            if not _is_int(value) or value < 0:
                raise ValueError("invalid_timestamp")
        if self.audio_end_us < self.audio_start_us:
            raise ValueError("invalid_audio_span")
        if self.valid_until_us <= self.created_at_us:
            raise ValueError("invalid_validity")

    @property
    def is_final(self) -> bool:
        return self.kind == "final"

    @property
    def ttl_us(self) -> int:
        return self.valid_until_us - self.created_at_us

    def is_expired(self, now_us: int) -> bool:
        """True once the half-open validity window has ended."""
        return now_us >= self.valid_until_us

    def to_dict(self) -> dict[str, Any]:
        return {
            "schema": self.schema,
            "event": "transcript." + self.kind,
            "kind": self.kind,
            "utterance_id": self.utterance_id,
            "revision": self.revision,
            "is_final": self.is_final,
            "text": self.text,
            "confidence": self.confidence,
            "audio_start_us": self.audio_start_us,
            "audio_end_us": self.audio_end_us,
            "created_at_us": self.created_at_us,
            "valid_from_us": self.created_at_us,
            "valid_until_us": self.valid_until_us,
            "ttl_us": self.ttl_us,
            "source": self.source.to_dict(),
            "backend": self.backend.to_dict(),
        }

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> "TranscriptEvent":
        if data.get("schema") != SCHEMA_TRANSCRIPT:
            raise ValueError("invalid_schema")
        source = SourceInfo(**data["source"])
        backend = BackendInfo(**data["backend"])
        return cls(
            utterance_id=data["utterance_id"],
            revision=data["revision"],
            kind=data["kind"],
            text=data["text"],
            confidence=data.get("confidence"),
            audio_start_us=data["audio_start_us"],
            audio_end_us=data["audio_end_us"],
            created_at_us=data["created_at_us"],
            valid_until_us=data["valid_until_us"],
            source=source,
            backend=backend,
        )


@dataclass(frozen=True)
class ControlEvent:
    """A trusted-local barge-in request (Redirect or Stop), not a transcript.

    barge_in_redirect maps to VoiceGate.redirect(seq, control_id, supersedes)
    and must be followed by new speech under a fresh utterance id.
    barge_in_stop maps to VoiceGate.stop(seq, control_id, reason).  Both carry
    the same monotonic validity window as transcripts.
    """

    kind: str
    control_id: int
    supersedes: tuple[int, ...]
    reason: Optional[str]
    created_at_us: int
    valid_until_us: int
    source: SourceInfo
    schema: str = SCHEMA_CONTROL

    def __post_init__(self) -> None:
        if self.schema != SCHEMA_CONTROL:
            raise ValueError("invalid_schema")
        if self.kind not in CONTROL_KINDS:
            raise ValueError("invalid_control_kind")
        if not _is_int(self.control_id) or self.control_id <= 0:
            raise ValueError("invalid_utterance")
        if not isinstance(self.supersedes, tuple) or any(
            not _is_int(x) or x <= 0 for x in self.supersedes
        ):
            raise ValueError("invalid_supersedes")
        if self.kind == "barge_in_redirect" and not self.supersedes:
            raise ValueError("empty_supersedes")
        if self.kind == "barge_in_stop" and self.supersedes:
            raise ValueError("stop_has_no_supersedes")
        if self.reason is not None and len(self.reason.encode("utf-8")) > 256:
            raise ValueError("stop_reason_too_long")
        if not _is_int(self.created_at_us) or self.created_at_us < 0:
            raise ValueError("invalid_timestamp")
        if not _is_int(self.valid_until_us) or self.valid_until_us <= self.created_at_us:
            raise ValueError("invalid_validity")

    def is_expired(self, now_us: int) -> bool:
        return now_us >= self.valid_until_us

    @property
    def ttl_us(self) -> int:
        return self.valid_until_us - self.created_at_us

    def to_dict(self) -> dict[str, Any]:
        return {
            "schema": self.schema,
            "event": "control." + self.kind,
            "kind": self.kind,
            "control_id": self.control_id,
            "supersedes": list(self.supersedes),
            "reason": self.reason,
            "created_at_us": self.created_at_us,
            "valid_from_us": self.created_at_us,
            "valid_until_us": self.valid_until_us,
            "ttl_us": self.ttl_us,
            "source": self.source.to_dict(),
        }
