"""Python mirror of the Rust VoiceGate / VoiceState voice control plane.

This module is a local front-end aid, NOT HyperReactor authority.  The real
authority is the Rust VoiceGate and Host; a cross-language conformance probe
(tools/local_audio/rust_gate_probe) compares these pure state transitions with
the compiled Rust VoiceState/VoiceGate.  Names, validation codes and ack kinds
follow kernel/src/voice.rs and the voice paths of kernel/src/host/mod.rs.
"""

from __future__ import annotations

import math
from collections import deque
from dataclasses import dataclass, field
from typing import Any, Iterable, Optional

MAX_UTTERANCE_BYTES_HARD = 1_048_576
MAX_PENDING_HARD = 1024
MAX_SUPERSEDES = 64
MAX_STOP_REASON_BYTES = 256
VOICE_STOP_REASON = "voice_stop"


class VoiceGateError(Exception):
    """Typed gate/state error; .code matches the Rust VoiceError code string."""

    def __init__(self, code: str):
        super().__init__(code)
        self.code = code


def _is_seq(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool)


def _validate_text(text: str) -> None:
    if not isinstance(text, str):
        raise VoiceGateError("missing_transcript")
    if not text.strip():
        raise VoiceGateError("empty_transcript")
    if len(text.encode("utf-8")) > MAX_UTTERANCE_BYTES_HARD:
        raise VoiceGateError("transcript_too_large")


def _validate_confidence(value: Optional[float]) -> None:
    if value is None:
        return
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise VoiceGateError("invalid_confidence")
    if not math.isfinite(float(value)) or not 0.0 <= float(value) <= 1.0:
        raise VoiceGateError("invalid_confidence")


def truncate_utterance(text: str, limit_bytes: int) -> tuple[str, int, bool]:
    """UTF-8 boundary truncation identical to Rust truncate_utterance."""
    raw = text.encode("utf-8")
    original = len(raw)
    if original <= limit_bytes:
        return text, original, False
    end = min(limit_bytes, original)
    while end > 0:
        try:
            bounded = raw[:end].decode("utf-8")
            break
        except UnicodeDecodeError:
            end -= 1
    else:
        bounded = ""
    return bounded, original, True


@dataclass(frozen=True)
class VoiceIndication:
    """Checked local indication; only VoiceGateMirror construction sets is_final."""

    seq: int
    utterance_id: int
    kind: str  # "query" | "redirect" | "stop"
    text: Optional[str] = None
    confidence: Optional[float] = None
    at_us: int = 0
    is_final: bool = False
    supersedes: tuple[int, ...] = ()
    reason: Optional[str] = None

    def to_probe_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "kind": self.kind,
            "seq": self.seq,
            "utterance_id": self.utterance_id,
            "at_us": self.at_us,
            "is_final": self.is_final,
        }
        if self.kind == "query":
            out.update(
                text=self.text,
                confidence=self.confidence,
            )
        elif self.kind == "redirect":
            out["supersedes"] = list(self.supersedes)
        else:
            out["reason"] = self.reason
        return out


class VoiceGateMirror:
    """Pure checked construction mirroring Rust VoiceGate::local()."""

    def query(
        self,
        seq: int,
        utterance_id: int,
        text: Optional[str],
        confidence: Optional[float],
        at_us: int,
    ) -> VoiceIndication:
        return self._query(seq, utterance_id, text, confidence, at_us, False)

    def query_final(
        self,
        seq: int,
        utterance_id: int,
        text: Optional[str],
        confidence: Optional[float],
        at_us: int,
    ) -> VoiceIndication:
        return self._query(seq, utterance_id, text, confidence, at_us, True)

    def _query(
        self,
        seq: int,
        utterance_id: int,
        text: Optional[str],
        confidence: Optional[float],
        at_us: int,
        final: bool,
    ) -> VoiceIndication:
        self._base(seq, utterance_id)
        if text is None:
            raise VoiceGateError("missing_transcript")
        _validate_text(text)
        _validate_confidence(confidence)
        if not _is_seq(at_us) or at_us < 0:
            raise VoiceGateError("invalid_timestamp")
        return VoiceIndication(
            seq=seq,
            utterance_id=utterance_id,
            kind="query",
            text=text,
            confidence=None if confidence is None else float(confidence),
            at_us=at_us,
            is_final=final,
        )

    def redirect(
        self,
        seq: int,
        utterance_id: int,
        supersedes: Iterable[int],
        at_us: int,
    ) -> VoiceIndication:
        self._base(seq, utterance_id)
        ids = tuple(supersedes)
        if not ids:
            raise VoiceGateError("empty_supersedes")
        if len(ids) > MAX_SUPERSEDES:
            raise VoiceGateError("too_many_supersedes")
        if not _is_seq(at_us) or at_us < 0:
            raise VoiceGateError("invalid_timestamp")
        return VoiceIndication(
            seq=seq,
            utterance_id=utterance_id,
            kind="redirect",
            at_us=at_us,
            supersedes=ids,
        )

    def stop(
        self,
        seq: int,
        utterance_id: int,
        reason: Optional[str],
        at_us: int,
    ) -> VoiceIndication:
        self._base(seq, utterance_id)
        if reason is not None:
            if not isinstance(reason, str):
                raise VoiceGateError("stop_reason_too_long")
            if len(reason.encode("utf-8")) > MAX_STOP_REASON_BYTES:
                raise VoiceGateError("stop_reason_too_long")
            if reason == "":
                reason = None
        if not _is_seq(at_us) or at_us < 0:
            raise VoiceGateError("invalid_timestamp")
        return VoiceIndication(
            seq=seq,
            utterance_id=utterance_id,
            kind="stop",
            at_us=at_us,
            reason=reason,
        )

    @staticmethod
    def _base(seq: int, utterance_id: int) -> None:
        if not _is_seq(seq) or seq <= 0:
            raise VoiceGateError("invalid_sequence")
        if not _is_seq(utterance_id) or utterance_id <= 0:
            raise VoiceGateError("invalid_utterance")


@dataclass
class PendingVoice:
    seq: int
    utterance_id: int
    text: str
    confidence: Optional[float]
    at_us: int
    original_bytes: int
    truncated: bool
    # Prototype-local TTL guard metadata (not part of Rust VoiceState):
    # bridge-supplied half-open event validity [created, valid_until).
    # Admission rechecks this at dispatch; None keeps pure Rust-like behavior.
    valid_until_us: Optional[int] = None


class VoiceStateMirror:
    """Port of the pure VoiceState queue/merge/dedupe/final logic.

    check_sequence() consumes the indication's seq before payload validation,
    exactly like the Rust state machine.  The host owns one instance; nothing
    is persisted or restored on restart.
    """

    def __init__(self, max_pending: int = 8, max_utterance_bytes: int = 8192):
        self.max_pending = max(1, min(int(max_pending), MAX_PENDING_HARD))
        self.max_utterance_bytes = max(1, min(int(max_utterance_bytes), MAX_UTTERANCE_BYTES_HARD))
        self.known_limit = max(32, min(4096, self.max_pending * 8))
        self.last_seq: Optional[int] = None
        self._pending: deque[PendingVoice] = deque()
        self.known: set[int] = set()
        self._known_order: deque[int] = deque()
        self.finalized: set[int] = set()

    # -- accessors ---------------------------------------------------------
    def pending_len(self) -> int:
        return len(self._pending)

    def pending(self) -> list[PendingVoice]:
        return list(self._pending)

    def front_pending(self) -> Optional[PendingVoice]:
        return self._pending[0] if self._pending else None

    def pending_of(self, utterance_id: int) -> Optional[PendingVoice]:
        for item in self._pending:
            if item.utterance_id == utterance_id:
                return item
        return None

    def is_known(self, utterance_id: int) -> bool:
        return utterance_id in self.known

    def is_finalized(self, utterance_id: int) -> bool:
        return utterance_id in self.finalized

    def is_pending(self, utterance_id: int) -> bool:
        return self.pending_of(utterance_id) is not None

    # -- sequence ----------------------------------------------------------
    def check_sequence(self, seq: int) -> None:
        if not _is_seq(seq) or seq <= 0:
            raise VoiceGateError("invalid_sequence")
        if self.last_seq is not None and seq <= self.last_seq:
            raise VoiceGateError("sequence_replay")
        self.last_seq = seq

    # -- known history -----------------------------------------------------
    def _remember(self, utterance_id: int) -> None:
        if utterance_id not in self.known:
            self.known.add(utterance_id)
            self._known_order.append(utterance_id)
        while len(self.known) > self.known_limit:
            if not self._known_order:
                break
            old = self._known_order.popleft()
            if self.is_pending(old):
                self._known_order.append(old)
                evicted = False
                for _ in range(len(self._known_order)):
                    if not self._known_order:
                        break
                    candidate = self._known_order.popleft()
                    if self.is_pending(candidate):
                        self._known_order.append(candidate)
                    else:
                        self.known.discard(candidate)
                        self.finalized.discard(candidate)
                        evicted = True
                        break
                if not evicted:
                    break
            else:
                self.known.discard(old)
                self.finalized.discard(old)

    def mark_finalized(self, utterance_id: int) -> bool:
        if utterance_id in self.known:
            self.finalized.add(utterance_id)
            return True
        return False

    # -- submissions -------------------------------------------------------
    def submit_query(
        self,
        seq: int,
        utterance_id: int,
        text: Optional[str],
        confidence: Optional[float],
        at_us: int,
        *,
        is_final: bool = False,
        valid_until_us: Optional[int] = None,
    ) -> tuple[str, int]:
        return self._submit(seq, utterance_id, text, confidence, at_us, is_final, valid_until_us)

    def submit_query_final(
        self,
        seq: int,
        utterance_id: int,
        text: Optional[str],
        confidence: Optional[float],
        at_us: int,
        *,
        valid_until_us: Optional[int] = None,
    ) -> tuple[str, int]:
        return self._submit(seq, utterance_id, text, confidence, at_us, True, valid_until_us)

    def _submit(
        self,
        seq: int,
        utterance_id: int,
        text: Optional[str],
        confidence: Optional[float],
        at_us: int,
        is_final: bool,
        valid_until_us: Optional[int] = None,
    ) -> tuple[str, int]:
        if not _is_seq(utterance_id) or utterance_id <= 0:
            raise VoiceGateError("invalid_utterance")
        if utterance_id in self.finalized:
            raise VoiceGateError("utterance_finalized")
        index = next(
            (i for i, p in enumerate(self._pending) if p.utterance_id == utterance_id),
            None,
        )
        if index is not None:
            pending = self._pending[index]
            validity = None if valid_until_us is None else int(valid_until_us)
            if text is not None:
                _validate_text(text)
                bounded, original_bytes, truncated = truncate_utterance(
                    text, self.max_utterance_bytes
                )
                if bounded == "":
                    raise VoiceGateError("empty_after_limit")
                _validate_confidence(confidence)
                pending.text = bounded
                pending.original_bytes = original_bytes
                pending.truncated = truncated
                pending.at_us = at_us
                pending.seq = seq
                pending.valid_until_us = validity
                if confidence is not None:
                    pending.confidence = float(confidence)
            elif confidence is not None:
                _validate_confidence(confidence)
                pending.confidence = float(confidence)
                pending.at_us = at_us
                pending.seq = seq
                pending.valid_until_us = validity
            else:
                pending.at_us = at_us
                pending.seq = seq
                pending.valid_until_us = validity
            if is_final:
                self.finalized.add(utterance_id)
            return ("updated", utterance_id)
        if utterance_id in self.known:
            return ("duplicate", utterance_id)
        if text is None:
            raise VoiceGateError("missing_transcript")
        _validate_text(text)
        _validate_confidence(confidence)
        if len(self._pending) >= self.max_pending:
            raise VoiceGateError("queue_full")
        bounded, original_bytes, truncated = truncate_utterance(
            text, self.max_utterance_bytes
        )
        if bounded == "":
            raise VoiceGateError("empty_after_limit")
        self._pending.append(
            PendingVoice(
                seq=seq,
                utterance_id=utterance_id,
                text=bounded,
                confidence=None if confidence is None else float(confidence),
                at_us=at_us,
                original_bytes=original_bytes,
                truncated=truncated,
                valid_until_us=None if valid_until_us is None else int(valid_until_us),
            )
        )
        self._remember(utterance_id)
        return ("new", utterance_id)

    # -- queue operations --------------------------------------------------
    def take_pending(self, utterance_id: int) -> Optional[PendingVoice]:
        for i, item in enumerate(self._pending):
            if item.utterance_id == utterance_id:
                del self._pending[i]
                return item
        return None

    def supersede_pending(self, ids: Iterable[int]) -> list[int]:
        seen: set[int] = set()
        removed: list[int] = []
        for item_id in ids:
            if item_id in seen:
                continue
            seen.add(item_id)
            pending = self.take_pending(item_id)
            if pending is not None:
                removed.append(item_id)
        return removed

    def clear_pending(self) -> list[int]:
        ids = [p.utterance_id for p in self._pending]
        self._pending.clear()
        return ids


@dataclass
class VoiceAck:
    seq: int
    utterance_id: int
    kind: str
    reason: Optional[str] = None
    round: Optional[int] = None
    queue_len: int = 0
    text_bytes: Optional[int] = None
    original_bytes: Optional[int] = None
    truncated: bool = False
    superseded: list[int] = field(default_factory=list)
    ignored: list[int] = field(default_factory=list)
    cancelled_rounds: list[int] = field(default_factory=list)

    @property
    def accepted(self) -> bool:
        return self.kind != "Rejected"

    def to_dict(self) -> dict[str, Any]:
        return {
            "seq": self.seq,
            "utterance_id": self.utterance_id,
            "kind": self.kind,
            "reason": self.reason,
            "round": self.round,
            "queue_len": self.queue_len,
            "text_bytes": self.text_bytes,
            "original_bytes": self.original_bytes,
            "truncated": self.truncated,
            "superseded": list(self.superseded),
            "ignored": list(self.ignored),
            "cancelled_rounds": list(self.cancelled_rounds),
        }


@dataclass
class DispatchedVoiceRequest:
    """The single outbound voice payload a started round would carry."""

    round: int
    seq: int
    utterance_id: int
    text: str
    confidence: Optional[float]
    at_us: int
    original_bytes: int
    truncated: bool


class VoiceHostMirror:
    """Small deterministic mirror of the Host voice control plane subset.

    It covers: enabled switch, strict seq consumption, pending admission via
    a simulated voice-lane capacity flag, partial merge, explicit final
    closure, bounded max_pending and dedupe, Redirect cancelling pending and
    live voice rounds only, Stop clearing pending and estopping, and live
    owner-rights checks at admission (no_fire / no_inference / no_commit).
    It is not a model transport or a full Host; tests use it to pin how the
    local-audio bridge maps onto documented Host semantics.
    """

    def __init__(
        self,
        *,
        enabled: bool = True,
        max_pending: int = 8,
        max_utterance_bytes: int = 8192,
        admission_open: bool = True,
        admission_reason: str = "voice_slots",
        rights: Optional[Iterable[str]] = None,
    ):
        self.enabled = enabled
        self.state = VoiceStateMirror(max_pending, max_utterance_bytes)
        self.rights: set[str] = set(rights if rights is not None else ("fire", "renew", "commit", "inference"))
        self.estopped: Optional[str] = None
        self.admission_open = admission_open
        self.admission_reason = admission_reason
        self.commit_in_flight = False
        self.rounds: dict[int, dict[str, Any]] = {}
        self.voice_rounds: dict[int, int] = {}
        self.dispatched: list[DispatchedVoiceRequest] = []
        self.events: list[tuple[str, dict[str, Any]]] = []
        self.next_round = 1
        self._voice_retry_reason: Optional[str] = None
        self.last_now = 0
        # Prototype-local extension: count of pending items dropped at an
        # admission/voice-entry TTL recheck (not a Rust Host counter).
        self.expired_pending = 0

    # -- configuration / observability ------------------------------------
    def grant(self, *rights: str) -> None:
        self.rights.update(rights)

    def revoke(self, *rights: str) -> None:
        for right in rights:
            self.rights.discard(right)

    def set_admission(self, open_: bool, reason: str = "voice_slots") -> None:
        self.admission_open = open_
        self.admission_reason = reason

    def _emit(self, name: str, data: dict[str, Any]) -> None:
        self.events.append((name, data))

    def events_named(self, name: str) -> list[dict[str, Any]]:
        return [data for event, data in self.events if event == name]

    def _prune_rounds(self) -> None:
        for utid in list(self.voice_rounds):
            rid = self.voice_rounds[utid]
            if rid not in self.rounds or self.rounds[rid]["status"] == "ended":
                del self.voice_rounds[utid]

    def active_voice_ids(self) -> list[int]:
        self._prune_rounds()
        return list(self.voice_rounds.keys())

    def pending_ids(self) -> list[int]:
        return [p.utterance_id for p in self.state.pending()]

    def outstanding_voice_ids(self) -> list[int]:
        out = self.active_voice_ids()
        for utid in self.pending_ids():
            if utid not in out:
                out.append(utid)
        return out

    def finish_round(self, utterance_id: int, outcome: str = "committed") -> bool:
        """Simulate the owning round ending (model completed / aborted)."""
        rid = self.voice_rounds.get(utterance_id)
        if rid is None or rid not in self.rounds:
            return False
        self.rounds[rid]["status"] = "ended"
        self.rounds[rid]["outcome"] = outcome
        del self.voice_rounds[utterance_id]
        return True

    # -- helpers -----------------------------------------------------------
    @staticmethod
    def _ack(ind: VoiceIndication, kind: str, reason: Optional[str] = None) -> VoiceAck:
        return VoiceAck(
            seq=ind.seq, utterance_id=ind.utterance_id, kind=kind, reason=reason
        )

    def _reject_ack(self, ind: VoiceIndication, now: int, code: str) -> VoiceAck:
        ack = self._ack(ind, "Rejected", code)
        self._emit(
            "voice.rejected",
            {
                "seq": ind.seq,
                "utterance_id": ind.utterance_id,
                "reason": code,
                "kind": "rejected",
            },
        )
        return ack

    def _owner_check(self) -> Optional[str]:
        if "fire" not in self.rights:
            return "no_fire"
        if "inference" not in self.rights:
            return "no_inference"
        if "commit" not in self.rights:
            return "no_commit"
        return None

    def _reject_pending_all(self, code: str) -> tuple[str, Any]:
        pending = self.state.pending()
        self.state.clear_pending()
        self._voice_retry_reason = None
        for item in pending:
            self._emit(
                "voice.rejected",
                {
                    "seq": item.seq,
                    "utterance_id": item.utterance_id,
                    "reason": code,
                    "kind": "rejected",
                },
            )
        return ("rejected", code)

    def _reject_expired(self, pending: PendingVoice) -> None:
        """Drop one expired pending item with a typed local rejection."""
        self.state.take_pending(pending.utterance_id)
        if self.state.pending_len() == 0:
            self._voice_retry_reason = None
        self.expired_pending += 1
        self._emit(
            "voice.rejected",
            {
                "seq": pending.seq,
                "utterance_id": pending.utterance_id,
                "reason": "stale_event",
                "kind": "expired",
            },
        )

    def expire_pending(self, now: int) -> list[int]:
        """Prototype-local TTL sweep over all pending items (Rust extension).

        Only items carrying bridge-supplied valid_until_us are eligible.
        Dropped items never dispatch and never emit voice.query/finalized.
        """
        dropped: list[int] = []
        for item in self.state.pending():
            if item.valid_until_us is not None and now >= item.valid_until_us:
                self._reject_expired(item)
                dropped.append(item.utterance_id)
        return dropped

    def _service_front(self, now: int) -> tuple[str, Any]:
        if self.estopped is not None:
            self.state.clear_pending()
            self._voice_retry_reason = None
            return ("none", None)
        front = self.state.front_pending()
        if front is None:
            return ("none", None)
        if front.valid_until_us is not None and now >= front.valid_until_us:
            # Half-open validity recheck right before pending admission.
            # Prototype-local, stricter than the current Rust Host (whose
            # pending items carry no valid_until and are not rechecked).
            self._reject_expired(front)
            return ("expired", "stale_event")
        owner_error = self._owner_check()
        if owner_error is not None:
            return self._reject_pending_all(owner_error)
        if not self.admission_open:
            reason = self.admission_reason
            self._voice_retry_reason = reason
            self._emit(
                "voice.queued",
                {
                    "seq": front.seq,
                    "utterance_id": front.utterance_id,
                    "reason": reason,
                    "queue_len": self.state.pending_len(),
                },
            )
            return ("queued", reason)
        pending = self.state.take_pending(front.utterance_id)
        if pending is None:
            return ("none", None)
        rid = self.next_round
        self.next_round += 1
        self.voice_rounds[pending.utterance_id] = rid
        self.rounds[rid] = {
            "utterance_id": pending.utterance_id,
            "seq": pending.seq,
            "status": "active",
            "text_bytes": len(pending.text.encode("utf-8")),
        }
        self.dispatched.append(
            DispatchedVoiceRequest(
                round=rid,
                seq=pending.seq,
                utterance_id=pending.utterance_id,
                text=pending.text,
                confidence=pending.confidence,
                at_us=pending.at_us,
                original_bytes=pending.original_bytes,
                truncated=pending.truncated,
            )
        )
        self._voice_retry_reason = None
        self._emit(
            "voice.query",
            {
                "status": "started",
                "seq": pending.seq,
                "utterance_id": pending.utterance_id,
                "round": rid,
                "bytes": len(pending.text.encode("utf-8")),
                "original_bytes": pending.original_bytes,
                "truncated": pending.truncated,
            },
        )
        return ("started", rid)

    def _finalize_ack(self, ind: VoiceIndication, ack: VoiceAck, now: int) -> None:
        if not ind.is_final or ack.kind not in ("Accepted", "Queued", "Finalized"):
            return
        if not self.state.mark_finalized(ack.utterance_id):
            return
        pending = self.state.pending_of(ack.utterance_id)
        if pending is not None:
            byte_len = len(pending.text.encode("utf-8"))
            original = pending.original_bytes
            truncated = pending.truncated
        else:
            byte_len = ack.text_bytes or 0
            original = ack.original_bytes or 0
            truncated = ack.truncated
        ack_kind = {"Finalized": "finalized", "Accepted": "accepted", "Queued": "queued"}[ack.kind]
        self._emit(
            "voice.query.finalized",
            {
                "seq": ind.seq,
                "utterance_id": ack.utterance_id,
                "ack_kind": ack_kind,
                "bytes": byte_len,
                "original_bytes": original,
                "truncated": truncated,
                "queue_len": self.state.pending_len(),
            },
        )

    # -- public voice entry ------------------------------------------------
    def voice_indication(
        self,
        ind: VoiceIndication,
        now: int,
        *,
        valid_until_us: Optional[int] = None,
    ) -> VoiceAck:
        self.last_now = now
        if not self.enabled:
            return self._ack(ind, "Rejected", "voice_disabled")
        try:
            self.state.check_sequence(ind.seq)
        except VoiceGateError as error:
            return self._reject_ack(ind, now, error.code)
        self._prune_rounds()
        if ind.kind == "stop":
            already = self.estopped is not None
            self.state.clear_pending()
            self.voice_rounds.clear()
            self._voice_retry_reason = None
            if not already:
                self.estopped = VOICE_STOP_REASON
                for rid, info in self.rounds.items():
                    if info["status"] == "active":
                        info["status"] = "ended"
                        info["outcome"] = "voice_stop"
                self._emit("estop", {"reason": VOICE_STOP_REASON, "source": "voice"})
                self._emit("voice.stopped", {"reason": VOICE_STOP_REASON, "detail": ind.reason})
            ack = self._ack(ind, "AlreadyStopped" if already else "Stopped", VOICE_STOP_REASON)
            ack.queue_len = self.state.pending_len()
            return ack
        if ind.kind == "redirect":
            return self._voice_redirect(ind, now)
        if ind.kind == "query":
            return self._voice_query(ind, now, valid_until_us=valid_until_us)
        return self._reject_ack(ind, now, "invalid_kind")

    def _voice_redirect(self, ind: VoiceIndication, now: int) -> VoiceAck:
        if self.estopped is not None:
            return self._reject_ack(ind, now, "estopped")
        if not ind.supersedes:
            return self._reject_ack(ind, now, "empty_supersedes")
        unique: list[int] = []
        seen: set[int] = set()
        for item in ind.supersedes:
            if item not in seen:
                seen.add(item)
                unique.append(item)
        removed = self.state.supersede_pending(unique)
        if removed:
            self._voice_retry_reason = None
        self._prune_rounds()
        superseded = list(removed)
        ignored: list[int] = []
        cancelled_rounds: list[int] = []
        for item in unique:
            if item in removed:
                continue
            rid = self.voice_rounds.get(item)
            if rid is None:
                ignored.append(item)
                continue
            info = self.rounds.get(rid)
            if info is None or info["status"] != "active" or info["utterance_id"] != item:
                ignored.append(item)
                continue
            info["status"] = "ended"
            info["outcome"] = "voice_redirect"
            del self.voice_rounds[item]
            superseded.append(item)
            cancelled_rounds.append(rid)
        self._emit(
            "voice.redirected",
            {
                "seq": ind.seq,
                "utterance_id": ind.utterance_id,
                "superseded": superseded,
                "ignored": ignored,
                "cancelled_rounds": cancelled_rounds,
                "reason": "voice_redirect",
            },
        )
        ack = self._ack(ind, "Redirected")
        ack.superseded = superseded
        ack.ignored = ignored
        ack.cancelled_rounds = cancelled_rounds
        ack.queue_len = self.state.pending_len()
        return ack

    def _voice_query(
        self, ind: VoiceIndication, now: int, *, valid_until_us: Optional[int] = None
    ) -> VoiceAck:
        if self.estopped is not None:
            return self._reject_ack(ind, now, "estopped")
        if valid_until_us is not None and now >= int(valid_until_us):
            # Direct host calls carrying an expired validity must not mutate
            # state; the bridge normally rejects this even earlier.
            return self._reject_ack(ind, now, "stale_event")
        utid = ind.utterance_id
        pending_existed = self.state.pending_of(utid) is not None
        if not pending_existed:
            # A new utterance entry may reclaim slots held by expired queued
            # text before the max_pending check.  An existing pending id is
            # updated first so a fresh final/partial can refresh its validity.
            self.expire_pending(now)
        try:
            acceptance = self.state.submit_query_final(
                ind.seq, utid, ind.text, ind.confidence, ind.at_us,
                valid_until_us=valid_until_us,
            ) if ind.is_final else self.state.submit_query(
                ind.seq, utid, ind.text, ind.confidence, ind.at_us,
                valid_until_us=valid_until_us,
            )
        except VoiceGateError as error:
            return self._reject_ack(ind, now, error.code)
        if pending_existed:
            self.expire_pending(now)
        kind, _ = acceptance
        if kind == "duplicate":
            ack = self._ack(ind, "Duplicate")
            ack.queue_len = self.state.pending_len()
            self._emit(
                "voice.query.duplicate",
                {"seq": ind.seq, "utterance_id": utid, "queue_len": ack.queue_len},
            )
            return ack
        if kind == "updated":
            pending = self.state.pending_of(utid)
            ack = self._ack(ind, "Finalized" if ind.is_final else "Updated")
            ack.queue_len = self.state.pending_len()
            byte_len = len(pending.text.encode("utf-8")) if pending else 0
            ack.text_bytes = byte_len
            ack.original_bytes = pending.original_bytes if pending else 0
            ack.truncated = pending.truncated if pending else False
            if ind.is_final:
                self._finalize_ack(ind, ack, now)
            else:
                self._emit(
                    "voice.query.updated",
                    {
                        "seq": ind.seq,
                        "utterance_id": utid,
                        "bytes": byte_len,
                        "original_bytes": ack.original_bytes,
                        "truncated": ack.truncated,
                        "queue_len": ack.queue_len,
                    },
                )
            return ack
        # brand-new pending utterance; remember whether it is still the front
        front = self.state.front_pending()
        reported = front if front is not None and front.utterance_id == utid else None
        byte_len = len(reported.text.encode("utf-8")) if reported else 0
        original = reported.original_bytes if reported else 0
        truncated = reported.truncated if reported else False
        if reported is None:
            reason = self._voice_retry_reason or "waiting_admission"
            ack = self._ack(ind, "Queued", reason)
            ack.queue_len = self.state.pending_len()
            ack.text_bytes = byte_len
            ack.original_bytes = original
            ack.truncated = truncated
            self._emit(
                "voice.queued",
                {
                    "seq": ind.seq,
                    "utterance_id": utid,
                    "reason": reason,
                    "queue_len": ack.queue_len,
                    "bytes": byte_len,
                    "original_bytes": original,
                    "truncated": truncated,
                },
            )
            self._finalize_ack(ind, ack, now)
            return ack
        if self.commit_in_flight:
            ack = self._ack(ind, "Queued", "voice_commit_pending")
            ack.queue_len = self.state.pending_len()
            ack.text_bytes = byte_len
            ack.original_bytes = original
            ack.truncated = truncated
            self._emit(
                "voice.queued",
                {
                    "seq": ind.seq,
                    "utterance_id": utid,
                    "reason": "voice_commit_pending",
                    "queue_len": ack.queue_len,
                    "bytes": byte_len,
                    "original_bytes": original,
                    "truncated": truncated,
                },
            )
            self._finalize_ack(ind, ack, now)
            return ack
        attempt_kind, attempt_value = self._service_front(now)
        if attempt_kind == "started":
            ack = self._ack(ind, "Accepted")
            ack.round = attempt_value
        elif attempt_kind == "queued":
            ack = self._ack(ind, "Queued", attempt_value)
        elif attempt_kind == "rejected":
            ack = self._ack(ind, "Rejected", attempt_value)
        elif attempt_kind == "expired":
            ack = self._ack(ind, "Rejected", "stale_event")
        else:
            ack = self._ack(ind, "Rejected", "not_started")
        ack.queue_len = self.state.pending_len()
        ack.text_bytes = byte_len
        ack.original_bytes = original
        ack.truncated = truncated
        self._finalize_ack(ind, ack, now)
        return ack

    # -- explicit host-step admission (no new indication) -----------------
    def try_admit_front(self, now: int) -> tuple[str, Any]:
        """Attempt to admit the oldest pending voice utterance at a host step."""
        self.last_now = now
        return self._service_front(now)

    def try_admit_all(self, now: int) -> list[tuple[str, Any]]:
        results: list[tuple[str, Any]] = []
        while self.state.pending_len() > 0:
            result = self._service_front(now)
            results.append(result)
            # An expired head was dropped with a typed outcome; keep looking
            # so stale text cannot block later valid pending utterances.
            if result[0] not in ("started", "expired"):
                break
        return results
