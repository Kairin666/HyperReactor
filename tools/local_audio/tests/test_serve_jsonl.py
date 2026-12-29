"""Resident JSONL worker must serve more than one transcribe request.

The bug: run_wav() finishes the request and pipeline.flush() closes the
pipeline/VAD; a second transcribe on the same worker raised
PipelineClosedError. The fix keeps one resident ASR backend and builds a
fresh VAD/pipeline/queue/bridge/host per request. These tests use a
deterministic fake ASR and the CLI transport function; test_real_models.py
also exercises the real CLI subprocess twice with the same resident CPU
sherpa backend.
"""

from __future__ import annotations

import json
import wave
from pathlib import Path

import numpy as np

from helpers import LengthBackend, ManualClock, make_worker, silence, tone

from local_audio.cli import serve_jsonl

SR = 16000


def _write_wav(path: Path, samples: np.ndarray) -> None:
    pcm = (np.clip(samples, -1.0, 1.0) * 32767.0).round().astype("<i2")
    with wave.open(str(path), "wb") as out:
        out.setnchannels(1)
        out.setsampwidth(2)
        out.setframerate(SR)
        out.writeframes(pcm.tobytes())


def test_same_serve_jsonl_consecutive_transcribes_succeed_and_match(tmp_path):
    wav_path = tmp_path / "synthetic-tone.wav"
    _write_wav(wav_path, np.concatenate([tone(800), silence(600)]))

    backend = LengthBackend(final_prefix="final")
    sessions = []

    def make_session():
        # Same resident backend every time, fresh VAD/pipeline/queue/bridge/host.
        session = make_worker(
            ManualClock(1_000_000),
            backend=backend,
            admission_open=False,
            partial_interval_ms=200,
            partial_min_audio_ms=200,
        )
        sessions.append(session)
        return session

    emitted: list[dict] = []
    lines = [
        json.dumps({"op": "stats"}),
        json.dumps({"op": "transcribe", "wav": str(wav_path), "chunk_ms": 100}),
        json.dumps({"op": "transcribe", "wav": str(wav_path), "chunk_ms": 100}),
        json.dumps({"op": "stats"}),
        json.dumps({"op": "shutdown"}),
    ]
    rc = serve_jsonl(make_session, lines, emitted.append, chunk_ms=100)
    assert rc == 0
    assert [o["event"] for o in emitted] == [
        "ready", "stats", "transcribe_result", "transcribe_result", "stats", "bye",
    ]
    assert not [o for o in emitted if o["event"] == "error"]
    first, second = emitted[2], emitted[3]
    assert first["finals"] and len(first["finals"]) == 1
    assert second["finals"] == first["finals"]
    assert first["event_counts"] == second["event_counts"]
    assert first["event_counts"]["partial"] >= 1 and first["event_counts"]["final"] == 1
    assert first["acks"] == second["acks"]
    assert [a["ack_kind"] for a in first["acks"]][0] == "Queued"
    assert [a["ack_kind"] for a in first["acks"]][-1] == "Finalized"
    # ready worker + one fresh session per transcribe; no session is reused
    assert len(sessions) == 3 and len({id(s) for s in sessions}) == 3
    assert all(s.backend is backend for s in sessions)
    assert sessions[1].pipeline is not sessions[2].pipeline
    assert sessions[1].vad is not sessions[2].vad
    assert sessions[1].pipeline._closed and sessions[2].pipeline._closed
    # exactly one model-level utterance slice per transcribe; backend was not reloaded
    assert backend.utterance_count == 2
    # after two requests the latest session is clean and its stats are queryable
    final_stats = emitted[4]["stats"]
    assert final_stats["pipeline"]["final_events"] == 1
    assert final_stats["pipeline"]["partial_events"] >= 1
    assert final_stats["backend_snapshot"]["latency_ms"]["final"]["count"] == 2
    assert final_stats["worker_uptime_s"] >= 0


def test_serve_jsonl_error_on_one_transcribe_does_not_poison_next_request(tmp_path):
    wav_path = tmp_path / "synthetic-tone.wav"
    _write_wav(wav_path, np.concatenate([tone(500), silence(400)]))
    backend = LengthBackend()
    sessions = []

    def make_session():
        session = make_worker(ManualClock(1_000_000), backend=backend, admission_open=False, partial_min_audio_ms=200)
        sessions.append(session)
        return session

    emitted: list[dict] = []
    lines = [
        json.dumps({"op": "transcribe", "wav": str(tmp_path / "missing.wav")}),
        json.dumps({"op": "transcribe", "wav": str(wav_path)}),
        json.dumps({"op": "shutdown"}),
    ]
    assert serve_jsonl(make_session, lines, emitted.append, chunk_ms=100) == 0
    assert emitted[1]["event"] == "error" and emitted[1]["code"] == "FileNotFoundError"
    assert emitted[2]["event"] == "transcribe_result"
    assert emitted[2]["finals"]
    assert emitted[3] == {"event": "bye"}
    assert len(sessions) == 2  # ready session + exactly one transcribe session (missing file never created one)
