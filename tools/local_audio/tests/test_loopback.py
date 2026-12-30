"""Fake soundcard/winsound loopback tests (never real hardware, never real audio)."""

from __future__ import annotations

import json
import sys
import types

import numpy as np
import pytest

from helpers import LengthBackend, ManualClock, make_worker, silence, tone
from local_audio import LoopbackError, MicrophoneError, SourceInfo, loopback_chunks, probe_loopback

SR = 16000


def _fake_loopback_modules(*, pcm=None, speaker_missing=False, microphone_missing=False, is_loopback=True, fail=None, empty=False, play_raises=False):
    sc = types.ModuleType("soundcard")
    state = {
        "cursor": 0, "recorder_calls": [], "read_requests": [], "streams": [],
        "entered": 0, "exited": 0, "default_speaker_calls": 0, "get_mic_calls": [],
        "pcm": None if pcm is None else np.asarray(pcm, dtype=np.float32).reshape(-1),
    }

    def default_speaker():
        state["default_speaker_calls"] += 1
        if speaker_missing:
            return None
        return types.SimpleNamespace(id="fake-speaker-id", name="Fake Speaker", channels=2)

    class FakeRecorder:
        def __init__(self, **kwargs):
            state["recorder_calls"].append(kwargs)
            state["streams"].append(self)
            self.closed = False
            self.calls = 0

        def __enter__(self):
            state["entered"] += 1
            if fail == "enter":
                raise OSError("WASAPI recorder open failed")
            return self

        def __exit__(self, exc_type, exc, tb):
            self.closed = True
            state["exited"] += 1
            return False

        def record(self, frames):
            state["read_requests"].append(frames)
            self.calls += 1
            if fail == "read":
                raise RuntimeError("WASAPI loopback read failed")
            if empty:
                return np.zeros((0, 2), dtype=np.float32)
            if state["pcm"] is not None:
                n = min(frames, max(0, len(state["pcm"]) - state["cursor"]))
                block = np.array(state["pcm"][state["cursor"] : state["cursor"] + n], dtype=np.float32, copy=True)
                state["cursor"] += int(block.size)
            else:
                block = np.zeros(frames, dtype=np.float32)
            # Stereo loopback frames duplicated in both channels; adapter downmixes mean -> block.
            return np.column_stack([block, block])

    def get_microphone(id=None, include_loopback=True):
        state["get_mic_calls"].append((id, include_loopback))
        if microphone_missing:
            return None
        return types.SimpleNamespace(
            isloopback=is_loopback, channels=2,
            recorder=lambda **kwargs: FakeRecorder(**kwargs),
        )

    sc.default_speaker = default_speaker
    sc.get_microphone = get_microphone

    ws = types.ModuleType("winsound")
    ws.SND_FILENAME = 0x20000
    ws.SND_ASYNC = 1
    ws.SND_PURGE = 0x40
    ws.play_calls = []

    def PlaySound(sound, flags):
        ws.play_calls.append((sound, flags))
        if play_raises and sound is not None:
            raise RuntimeError("playback failed")

    ws.PlaySound = PlaySound
    return sc, ws, state


def _install(monkeypatch, sc, ws) -> None:
    monkeypatch.setitem(sys.modules, "soundcard", sc)
    monkeypatch.setitem(sys.modules, "winsound", ws)


def test_loopback_chunks_fake_soundcard_downmixes_and_plays_synthetic_wav(monkeypatch, tmp_path):
    pcm = (np.arange(6400, dtype=np.float32) / 6400.0)
    sc, ws, state = _fake_loopback_modules(pcm=pcm)
    _install(monkeypatch, sc, ws)
    wav_path = tmp_path / "synthetic.wav"
    wav_path.write_bytes(b"RIFF-fake-synthetic-wav")
    before = {p.name for p in tmp_path.iterdir()}
    chunks = list(loopback_chunks(seconds=0.4, chunk_ms=100, sample_rate_hz=SR, play_wav=str(wav_path)))
    assert len(chunks) == 4 and all(c.dtype == np.float32 and len(c) == 1600 for c in chunks)
    assert np.allclose(np.concatenate(chunks), pcm, atol=1e-6)
    assert state["recorder_calls"] == [{"samplerate": SR, "channels": 2, "blocksize": 1600}]
    assert state["get_mic_calls"] == [("fake-speaker-id", True)]
    assert state["read_requests"] == [1600, 1600, 1600, 1600] and state["cursor"] == 6400
    assert state["entered"] == 1 and state["exited"] == 1 and state["streams"][0].closed is True
    assert ws.play_calls == [(str(wav_path), ws.SND_FILENAME | ws.SND_ASYNC), (None, ws.SND_PURGE)]
    assert {p.name for p in tmp_path.iterdir()} == before  # adapter wrote no files/raw audio
    assert "samples" not in state and "audio" not in state


def test_probe_loopback_fake_soundcard_stats_only(monkeypatch, tmp_path):
    pcm = np.full(6400, 0.25, dtype=np.float32)
    sc, ws, state = _fake_loopback_modules(pcm=pcm)
    _install(monkeypatch, sc, ws)
    monkeypatch.chdir(tmp_path)
    result = probe_loopback(seconds=0.4, chunk_ms=100)
    assert result["input_source"] == "wasapi_loopback" and result["opened"] is True
    assert result["frames"] == 6400 and result["capture_seconds"] == 0.4
    assert result["rms_dbfs"] == pytest.approx(-12.04, abs=0.01) and result["peak"] == pytest.approx(0.25, abs=1e-6)
    assert result["raw_audio_saved"] is False and result["error"] is None
    assert "samples" not in result and "audio" not in result and "pcm" not in result
    assert "stats only" in result["note"]
    json.dumps(result)
    assert list(tmp_path.iterdir()) == []
    assert state["exited"] == 1 and state["streams"][0].closed is True


def test_loopback_failures_are_typed_no_fallback_and_cli_exits_nonzero(monkeypatch, tmp_path, capsys):
    # Missing optional dependency.
    monkeypatch.setitem(sys.modules, "soundcard", None)
    with pytest.raises(LoopbackError) as info:
        list(loopback_chunks(seconds=0.2, chunk_ms=100))
    assert (info.value.error_kind, info.value.code) == ("loopback_error", "soundcard_unavailable")
    assert info.value.to_dict()["error"] == "loopback_error"
    # Device/microphone route failures; must never fall back to the physical mic.
    cases = [
        ({"speaker_missing": True}, "loopback_device_unavailable"),
        ({"microphone_missing": True}, "loopback_device_unavailable"),
        ({"is_loopback": False}, "loopback_device_unavailable"),
        ({"fail": "enter"}, "loopback_open_failed"),
        ({"fail": "read"}, "loopback_read_failed"),
        ({"empty": True}, "loopback_read_empty"),
    ]
    for kwargs, expected_code in cases:
        sc, ws, state = _fake_loopback_modules(**kwargs)
        _install(monkeypatch, sc, ws)
        with pytest.raises(LoopbackError) as info:
            list(loopback_chunks(seconds=0.2, chunk_ms=100))
        assert info.value.code == expected_code, (kwargs, info.value.code)
        assert info.value.error_kind == "loopback_error"
        assert json.dumps(info.value.to_dict())
        if expected_code == "loopback_device_unavailable":
            assert state["recorder_calls"] == []
    # Invalid args validate before importing soundcard and are typed loopback_error.
    for kwargs, expected_code in [
        ({"seconds": 0}, "invalid_capture_duration"),
        ({"seconds": 60.01}, "capture_duration_too_long"),
        ({"seconds": 0.2, "chunk_ms": 0}, "invalid_chunk_ms"),
        ({"seconds": 0.2, "sample_rate_hz": 0}, "invalid_sample_rate"),
    ]:
        monkeypatch.setitem(sys.modules, "soundcard", None)
        with pytest.raises(LoopbackError) as info:
            list(loopback_chunks(**kwargs))
        assert info.value.code == expected_code
    # Missing play_wav and winsound playback failure are typed and cleanup-safe.
    sc, ws, state = _fake_loopback_modules()
    _install(monkeypatch, sc, ws)
    with pytest.raises(LoopbackError) as info:
        list(loopback_chunks(seconds=0.2, chunk_ms=100, play_wav=str(tmp_path / "missing.wav")))
    assert info.value.code == "loopback_playback_file_missing"
    wav_path = tmp_path / "synthetic.wav"
    wav_path.write_bytes(b"RIFF-fake")
    sc, ws, state = _fake_loopback_modules(play_raises=True)
    _install(monkeypatch, sc, ws)
    with pytest.raises(LoopbackError) as info:
        list(loopback_chunks(seconds=0.2, chunk_ms=100, play_wav=str(wav_path)))
    assert info.value.code == "loopback_playback_failed"
    assert state["exited"] == 1 and state["streams"][0].closed is True
    # CLI typed failure (missing soundcard) exits 5, writes no outputs, no fallback.
    import local_audio.cli as cli
    clock = ManualClock(1_000_000)
    worker = make_worker(clock, admission_open=False, partial_interval_ms=200, partial_min_audio_ms=200)
    monkeypatch.setattr(cli, "_build_worker", lambda args: worker)
    monkeypatch.chdir(tmp_path)
    monkeypatch.setitem(sys.modules, "soundcard", None)
    rc = cli.main([
        "run-microphone", "--input-source", "loopback", "--asr", "sherpa", "--device", "cpu",
        "--cache-dir", "unused", "--vad", "energy", "--seconds", "0.2",
        "--summary-out", str(tmp_path / "summary.json"), "--stats-out", str(tmp_path / "stats.json"),
        "--jsonl-out", str(tmp_path / "events.jsonl"),
    ])
    captured = capsys.readouterr()
    assert rc == 5
    error = json.loads(captured.out)
    assert (error["event"], error["error"], error["code"]) == ("error", "loopback_error", "soundcard_unavailable")
    assert worker.host.events == [] and worker.host.dispatched == []
    # The only file present is the synthetic playback fixture made above; no outputs.
    assert {p.name for p in tmp_path.iterdir()} == {"synthetic.wav"}
    # --play-wav with microphone input is rejected typed, not treated as fallback.
    rc2 = cli.main([
        "run-microphone", "--input-source", "microphone", "--play-wav", str(wav_path),
        "--asr", "sherpa", "--device", "cpu", "--cache-dir", "unused", "--seconds", "0.2",
    ])
    captured2 = capsys.readouterr()
    assert rc2 == 5
    error2 = json.loads(captured2.out)
    assert (error2["error"], error2["code"]) == ("microphone_error", "invalid_microphone_option")


def test_run_microphone_cli_loopback_fake_soundcard_outputs_wasapi_summary(monkeypatch, tmp_path, capsys):
    import local_audio.cli as cli
    audio = np.concatenate([tone(800), silence(600)])
    sc, ws, state = _fake_loopback_modules(pcm=audio)
    _install(monkeypatch, sc, ws)
    wav_path = tmp_path / "synthetic.wav"
    wav_path.write_bytes(b"RIFF-fake-synthetic")
    outputs = tmp_path / "out"
    outputs.mkdir()
    monkeypatch.chdir(outputs)
    clock = ManualClock(1_000_000)
    worker = make_worker(
        clock, admission_open=False, partial_interval_ms=200, partial_min_audio_ms=200,
        max_queue=8, max_pending=8, ttl_partial_us=5_000_000, ttl_final_us=10_000_000,
    )
    monkeypatch.setattr(cli, "_build_worker", lambda args: worker)
    label = "unit-test fake soundcard loopback + fake LengthBackend; synthetic tone, not real audio"
    rc = cli.main([
        "run-microphone", "--input-source", "loopback", "--play-wav", str(wav_path),
        "--asr", "sherpa", "--device", "cpu", "--cache-dir", "unused",
        "--vad", "energy", "--seconds", "1.4", "--chunk-ms", "100",
        "--partial-interval-ms", "200", "--partial-min-audio-ms", "200",
        "--ttl-partial-ms", "5000", "--ttl-final-ms", "10000", "--max-queue", "8", "--max-pending", "8",
        "--admission", "closed", "--provenance", label,
        "--jsonl-out", str(outputs / "events.jsonl"), "--stats-out", str(outputs / "stats.json"),
        "--summary-out", str(outputs / "summary.json"),
    ])
    captured = capsys.readouterr()
    assert rc == 0, (captured.out[-1200:], captured.err[-1200:])
    summary = json.loads(captured.out)
    source = summary["source"]
    assert source["kind"] == "wasapi_loopback" and source["id"] == "loopback:default-speaker"
    assert source["device"] is None and source["raw_audio_saved"] is False
    assert source["source_frames"] == source["processed_samples"] == 22400
    assert source["chunks"] == 14 and source["duration_us"] == 1_400_000 and source["capture_seconds"] == 1.4
    assert source["provenance"] == label and "sha256" not in source and "bytes" not in source
    run = summary["run"]
    assert run["input"] == "soundcard WASAPI loopback default speaker"
    assert run["playback"] == "winsound async synthetic/public WAV" and run["pace"] is False and run["seconds"] == 1.4
    assert summary["event_counts"]["final"] == 1 and summary["event_counts"]["partial"] >= 2
    assert summary["results"][-1]["ack_kind"] == "Finalized"
    assert summary["admission_after_run"] == [{"outcome": "started", "round": 1, "reason": None}]
    assert summary["dispatched"][0]["text"] == summary["finals"][0]["text"]
    assert summary["stats"]["asr"] == "fake-length-asr"  # fake backend clearly visible
    assert summary["stats"]["queue"]["max_len_observed"] == 1
    assert {p.name for p in outputs.iterdir()} == {"events.jsonl", "stats.json", "summary.json"}
    records = [json.loads(line) for line in (outputs / "events.jsonl").read_text(encoding="utf-8").splitlines()]
    transcripts = [r for r in records if r.get("record") == "transcript"]
    assert transcripts and all(r["source"]["kind"] == "wasapi_loopback" for r in transcripts)
    assert ws.play_calls == [(str(wav_path), ws.SND_FILENAME | ws.SND_ASYNC), (None, ws.SND_PURGE)]
    assert state["cursor"] == 22400 and state["exited"] == 1 and state["streams"][0].closed is True
    assert state["recorder_calls"] == [{"samplerate": 16000, "channels": 2, "blocksize": 1600}]
    assert state["get_mic_calls"] == [("fake-speaker-id", True)]
