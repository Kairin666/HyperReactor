"""Map local-audio transcript/control events onto the VoiceGate semantics.

Mapping (pinned by tests):
  partial transcript -> VoiceGate.query(seq, utterance_id, text, confidence, at_us)
  final transcript   -> VoiceGate.query_final(...)
  barge_in_redirect  -> VoiceGate.redirect(seq, control_id, supersedes, at_us)
  barge_in_stop      -> VoiceGate.stop(seq, control_id, reason, at_us)

The bridge is the trusted local front end: it checks each event's validity
window before constructing an indication, assigns strictly increasing seq,
guards per-utterance revision monotonicity/final closure, and forwards the
indication to the host.  Existing host rules (pending merge, Duplicate,
utterance_finalized, queue_full, no_fire, estopped, Redirect, Stop) are NOT
reimplemented here; host.voice_indication returns the authoritative ack.
"""

from __future__ import annotations

from collections import OrderedDict
from dataclasses import dataclass
from typing import Any, Callable, Optional, Union

from .events import ControlEvent, SourceInfo, TranscriptEvent
from .gate import (
    VoiceAck,
    VoiceGateError,
    VoiceGateMirror,
    VoiceIndication,
)


@dataclass
class BridgeResult:
    status: str
    reason: Optional[str] = None
    event_kind: Optional[str] = None
    utterance_id: Optional[int] = None
    revision: Optional[int] = None
    indication: Optional[VoiceIndication] = None
    ack: Optional[VoiceAck] = None
    now_us: int = 0

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "status": self.status,
            "reason": self.reason,
            "event_kind": self.event_kind,
            "utterance_id": self.utterance_id,
            "revision": self.revision,
            "now_us": self.now_us,
            "ack": None if self.ack is None else self.ack.to_dict(),
            "indication": None if self.indication is None else self.indication.to_probe_dict(),
        }
        return out


InputEvent = Union[TranscriptEvent, ControlEvent]


class VoiceBridge:
    """Trusted local front end from typed audio events to VoiceGate + host."""

    def __init__(
        self,
        gate: VoiceGateMirror,
        host: Any,
        clock_us: Callable[[], int],
        *,
        source: Optional[SourceInfo] = None,
        control_ttl_us: int = 2_000_000,
        max_tracked_utterances: int = 4096,
        history_limit: int = 2048,
    ):
        self.gate = gate
        self.host = host
        self.clock_us = clock_us
        self.source = source
        self.control_ttl_us = int(control_ttl_us)
        self.max_tracked_utterances = int(max_tracked_utterances)
        self.history_limit = int(history_limit)
        self._next_seq = 0
        self._last_revision: dict[int, int] = {}
        self._closed: set[int] = set()
        self._track_order: OrderedDict[int, None] = OrderedDict()
        self.history: list[BridgeResult] = []
        self.counters: dict[str, int] = {}

    # -- bookkeeping -------------------------------------------------------
    def _allocate_seq(self) -> int:
        self._next_seq += 1
        return self._next_seq

    def _count(self, status: str) -> None:
        self.counters[status] = self.counters.get(status, 0) + 1

    def _remember(self, utterance_id: int) -> None:
        if utterance_id in self._track_order:
            return
        self._track_order[utterance_id] = None
        while len(self._track_order) > self.max_tracked_utterances:
            old, _ = self._track_order.popitem(last=False)
            self._last_revision.pop(old, None)
            self._closed.discard(old)

    def _close(self, utterance_id: int) -> None:
        self._remember(utterance_id)
        self._closed.add(utterance_id)

    def _result(self, result: BridgeResult, keep: bool = True) -> BridgeResult:
        self._count(result.status)
        if keep:
            self.history.append(result)
            if len(self.history) > self.history_limit:
                del self.history[: -self.history_limit]
        return result

    # -- event submission --------------------------------------------------
    def handle(self, event: InputEvent, now_us: Optional[int] = None) -> BridgeResult:
        now = int(self.clock_us() if now_us is None else now_us)
        kind = event.kind
        if isinstance(event, TranscriptEvent):
            utid = event.utterance_id
            if now >= event.valid_until_us:
                return self._result(
                    BridgeResult("expired", "stale_event", kind, utid, event.revision, now_us=now)
                )
            if utid in self._closed:
                return self._result(
                    BridgeResult("late_after_final", "utterance_closed", kind, utid, event.revision, now_us=now)
                )
            last = self._last_revision.get(utid, 0)
            if event.revision <= last:
                return self._result(
                    BridgeResult("stale_revision", "non_monotonic_revision", kind, utid, event.revision, now_us=now)
                )
            self._remember(utid)
            seq = self._allocate_seq()
            try:
                if event.is_final:
                    indication = self.gate.query_final(
                        seq, utid, event.text, event.confidence, event.created_at_us
                    )
                else:
                    indication = self.gate.query(
                        seq, utid, event.text, event.confidence, event.created_at_us
                    )
            except VoiceGateError as error:
                ack = None
                self._last_revision[utid] = event.revision
                return self._result(
                    BridgeResult("gate_rejected", error.code, kind, utid, event.revision, None, None, now)
                )
            self._last_revision[utid] = event.revision
            # Carry the accepted event's half-open valid_until into the
            # prototype Host mirror so queued pending text is rechecked at
            # actual admission (local stricter guard; Rust Host lacks it).
            ack = self.host.voice_indication(indication, now, valid_until_us=event.valid_until_us)
            if event.is_final and ack.kind != "Rejected":
                self._close(utid)
            elif event.is_final and ack.reason == "utterance_finalized":
                self._close(utid)
            status = "host_rejected" if ack.kind == "Rejected" else "submitted"
            return self._result(
                BridgeResult(status, ack.reason, kind, utid, event.revision, indication, ack, now)
            )
        if isinstance(event, ControlEvent):
            utid = event.control_id
            if now >= event.valid_until_us:
                return self._result(BridgeResult("expired", "stale_event", kind, utid, now_us=now))
            seq = self._allocate_seq()
            try:
                if kind == "barge_in_redirect":
                    indication = self.gate.redirect(seq, utid, event.supersedes, event.created_at_us)
                else:
                    indication = self.gate.stop(seq, utid, event.reason, event.created_at_us)
            except VoiceGateError as error:
                return self._result(
                    BridgeResult("gate_rejected", error.code, kind, utid, None, None, None, now)
                )
            ack = self.host.voice_indication(indication, now)
            if kind == "barge_in_redirect" and ack.kind != "Rejected":
                for old in event.supersedes:
                    self._close(old)
            status = "host_rejected" if ack.kind == "Rejected" else "submitted"
            return self._result(
                BridgeResult(status, ack.reason, kind, utid, None, indication, ack, now)
            )
        raise TypeError("unsupported event type")

    # -- optional control constructors ------------------------------------
    def make_redirect_event(
        self,
        control_id: int,
        supersedes: list[int],
        *,
        now_us: Optional[int] = None,
        reason: Optional[str] = None,
        source: Optional[SourceInfo] = None,
    ) -> ControlEvent:
        created = int(self.clock_us() if now_us is None else now_us)
        return ControlEvent(
            kind="barge_in_redirect",
            control_id=control_id,
            supersedes=tuple(supersedes),
            reason=reason,
            created_at_us=created,
            valid_until_us=created + self.control_ttl_us,
            source=source or self.source or SourceInfo("unknown", "unknown", 16000, 1),
        )

    def make_stop_event(
        self,
        control_id: int,
        *,
        now_us: Optional[int] = None,
        reason: Optional[str] = "barge_in_stop",
        source: Optional[SourceInfo] = None,
    ) -> ControlEvent:
        created = int(self.clock_us() if now_us is None else now_us)
        return ControlEvent(
            kind="barge_in_stop",
            control_id=control_id,
            supersedes=(),
            reason=reason,
            created_at_us=created,
            valid_until_us=created + self.control_ttl_us,
            source=source or self.source or SourceInfo("unknown", "unknown", 16000, 1),
        )

    def stats(self) -> dict[str, Any]:
        return {
            "next_seq": self._next_seq,
            "submitted_events": self.counters.get("submitted", 0),
            "host_rejected": self.counters.get("host_rejected", 0),
            "expired": self.counters.get("expired", 0),
            "late_after_final": self.counters.get("late_after_final", 0),
            "stale_revision": self.counters.get("stale_revision", 0),
            "gate_rejected": self.counters.get("gate_rejected", 0),
            "counters": dict(self.counters),
            "tracked_utterances": len(self._track_order),
            "closed_utterances": len(self._closed),
        }
