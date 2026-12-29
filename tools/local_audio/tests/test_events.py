import dataclasses
import json

import pytest

from local_audio import BackendInfo, ControlEvent, SourceInfo, TranscriptEvent
from local_audio.events import SCHEMA_CONTROL, SCHEMA_TRANSCRIPT
from helpers import make_event


SOURCE = SourceInfo("wav_file_chunks", "sample.wav", 16000, 1, "monotonic_us", paced=True)
BACKEND = BackendInfo("faster-whisper", "tiny", "cuda", "float16", "silero_vad_onnx", "silero_vad.onnx")


def test_transcript_event_roundtrip_and_contract_fields():
    event = TranscriptEvent(
        utterance_id=7,
        revision=2,
        kind="partial",
        text="hello world",
        confidence=0.75,
        audio_start_us=100_000,
        audio_end_us=650_000,
        created_at_us=5_000_000,
        valid_until_us=6_500_000,
        source=SOURCE,
        backend=BACKEND,
    )
    data = event.to_dict()
    assert data["schema"] == SCHEMA_TRANSCRIPT
    assert data["event"] == "transcript.partial"
    assert data["is_final"] is False
    assert data["ttl_us"] == 1_500_000
    assert data["valid_from_us"] == data["created_at_us"] == 5_000_000
    assert data["source"] == SOURCE.to_dict()
    assert data["backend"] == BACKEND.to_dict()
    assert json.loads(json.dumps(data, ensure_ascii=False)) == data
    assert TranscriptEvent.from_dict(data) == event
    # validity is half-open [created_at_us, valid_until_us)
    assert not event.is_expired(6_499_999)
    assert event.is_expired(6_500_000)
    assert event.is_expired(6_500_001)


def test_final_event_shape_and_frozen():
    event = make_event("final", utterance_id=9, revision=4, text="done", created_at_us=10, ttl_us=20_000)
    assert event.is_final and event.kind == "final"
    assert event.to_dict()["event"] == "transcript.final"
    assert event.is_expired(20_010) and not event.is_expired(20_009)
    with pytest.raises(dataclasses.FrozenInstanceError):
        event.text = "mutated"  # type: ignore[misc]


@pytest.mark.parametrize(
    "change, code",
    [
        ({"utterance_id": 0}, "invalid_utterance"),
        ({"utterance_id": True}, "invalid_utterance"),
        ({"revision": 0}, "invalid_revision"),
        ({"kind": "pending"}, "invalid_kind"),
        ({"text": ""}, "empty_transcript"),
        ({"text": "   "}, "empty_transcript"),
        ({"confidence": -0.01}, "invalid_confidence"),
        ({"confidence": 1.01}, "invalid_confidence"),
        ({"confidence": float("nan")}, "invalid_confidence"),
        ({"confidence": float("inf")}, "invalid_confidence"),
        ({"confidence": True}, "invalid_confidence"),
        ({"audio_end_us": 1}, "invalid_audio_span"),
        ({"created_at_us": -1}, "invalid_timestamp"),
        ({"valid_until_us": 1_000_000}, "invalid_validity"),
    ],
)
def test_transcript_event_validation(change, code):
    base = dict(
        utterance_id=1,
        revision=1,
        kind="partial",
        text="x",
        confidence=0.5,
        audio_start_us=2,
        audio_end_us=3,
        created_at_us=1_000_000,
        valid_until_us=2_000_000,
        source=SOURCE,
        backend=BACKEND,
    )
    base.update(change)
    with pytest.raises(ValueError, match=code):
        TranscriptEvent(**base)


def test_control_events_redirect_and_stop_shapes():
    redir = ControlEvent(
        "barge_in_redirect",
        control_id=101,
        supersedes=(100,),
        reason="new_speech",
        created_at_us=10,
        valid_until_us=20,
        source=SOURCE,
    )
    data = redir.to_dict()
    assert data["schema"] == SCHEMA_CONTROL
    assert data["event"] == "control.barge_in_redirect"
    assert data["supersedes"] == [100]
    assert data["ttl_us"] == 10
    assert redir.is_expired(20) and not redir.is_expired(19)
    stop = ControlEvent("barge_in_stop", 102, (), "barge_in_stop", 10, 20, SOURCE)
    assert stop.to_dict()["supersedes"] == []


def test_control_event_validation():
    with pytest.raises(ValueError, match="invalid_control_kind"):
        ControlEvent("other", 1, (), None, 1, 2, SOURCE)
    with pytest.raises(ValueError, match="empty_supersedes"):
        ControlEvent("barge_in_redirect", 2, (), None, 1, 2, SOURCE)
    with pytest.raises(ValueError, match="invalid_supersedes"):
        ControlEvent("barge_in_redirect", 2, (0,), None, 1, 2, SOURCE)
    with pytest.raises(ValueError, match="stop_has_no_supersedes"):
        ControlEvent("barge_in_stop", 2, (1,), None, 1, 2, SOURCE)
    with pytest.raises(ValueError, match="stop_reason_too_long"):
        ControlEvent("barge_in_stop", 2, (), "x" * 257, 1, 2, SOURCE)
    with pytest.raises(ValueError, match="invalid_validity"):
        ControlEvent("barge_in_stop", 2, (), None, 5, 5, SOURCE)
