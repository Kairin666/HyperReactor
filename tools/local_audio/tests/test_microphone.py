"""Deterministic fake-device tests for probe_microphone (never real hardware).

Every test injects a fake sounddevice module into sys.modules before calling
probe_microphone. No real InputStream, microphone permission prompt, device or
recording is involved; cwd is a fresh empty tmp_path and must remain empty.
"""

from __future__ import annotations

import json
import sys
import types

import numpy as np
import pytest

from fake_microphone import fake_sounddevice
from helpers import LengthBackend, ManualClock, make_worker, silence, tone
from local_audio import MicrophoneError, SourceInfo, microphone_chunks, probe_microphone


def _fake_sounddevice(*, value: float = 0.25, fail: str | None = None, fail_on_read: int = 2):
    mod = types.ModuleType("sounddevice")
    mod.__version__ = "0.5.6-fake"
    mod.default = types.SimpleNamespace(device=[7, -1])
    mod.query_calls = []
    mod.input_calls = []
    mod.read_requests = []
    mod.streams = []
    mod.entered = 0
    mod.exited = 0
    mod.fail = fail
    mod.fail_on_read = fail_on_read

    def query_devices(device=None, kind=None):
        mod.query_calls.append((device, kind))
        if mod.fail == "query":
            raise PermissionError("microphone permission denied")
        return {
            "name": "Fake microphone array",
            "hostapi": 2,
            "max_input_channels": 1,
            "default_samplerate": 48000.0,
        }

    class FakeInputStream:
        def __init__(self, **kwargs):
            mod.input_calls.append(kwargs)
            self.closed = False
            self.reads = 0
            mod.streams.append(self)

        def __enter__(self):
            mod.entered += 1
            if mod.fail == "enter":
                raise PermissionError("microphone permission denied")
            return self

        def __exit__(self, exc_type, exc, tb):
            self.closed = True
            mod.exited += 1
            return False

        def read(self, frames):
            self.reads += 1
            mod.read_requests.append(frames)
            if mod.fail == "read" and self.reads >= mod.fail_on_read:
                raise RuntimeError("stream read failed")
            return np.full((frames, 1), value, dtype=np.float32), False

    mod.query_devices = query_devices
    mod.InputStream = FakeInputStream
    return mod


def _assert_no_audio_payload(result: dict, tmp_path) -> None:
    assert result["raw_audio_saved"] is False
    for key in ("samples", "chunks", "pcm", "audio"):
        assert key not in result
    assert not any(isinstance(v, (np.ndarray, bytes)) for v in result.values())
    json.dumps(result)  # stats-only, JSON-serialisable result
    assert list(tmp_path.iterdir()) == []  # no file was written


def test_probe_microphone_fake_default_device_reads_half_second_stats_only(monkeypatch, tmp_path):
    fake = _fake_sounddevice(value=0.25)
    monkeypatch.setitem(sys.modules, "sounddevice", fake)
    monkeypatch.chdir(tmp_path)
    result = probe_microphone(seconds=0.5)
    assert result["opened"] is True
    assert result["device"] is None and result["device_index"] == 7
    assert result["device_name"] == "Fake microphone array"
    assert result["hostapi"] == 2 and result["max_input_channels"] == 1
    assert result["default_samplerate_hz"] == 48000.0
    assert result["requested_sample_rate_hz"] == 16000
    assert result["sounddevice_version"] == "0.5.6-fake"
    assert fake.query_calls == [(None, "input")]
    assert fake.input_calls == [{
        "device": None,
        "samplerate": 16000,
        "channels": 1,
        "dtype": "float32",
        "blocksize": 1600,
    }]
    assert fake.read_requests == [1600, 1600, 1600, 1600, 1600]
    assert fake.entered == 1 and fake.exited == 1
    assert len(fake.streams) == 1 and fake.streams[0].closed is True
    assert result["frames"] == 8000
    assert result["capture_seconds"] == 0.5
    assert abs(result["rms_dbfs"] - (-12.04)) < 0.01
    assert result["peak"] == pytest.approx(0.25, abs=1e-6)
    assert "overflowed" not in result
    _assert_no_audio_payload(result, tmp_path)


def test_probe_microphone_fake_explicit_device_and_custom_blocksize(monkeypatch, tmp_path):
    fake = _fake_sounddevice(value=0.5)
    monkeypatch.setitem(sys.modules, "sounddevice", fake)
    monkeypatch.chdir(tmp_path)
    result = probe_microphone(device=3, sample_rate_hz=16000, seconds=0.5, blocksize=3200)
    assert result["opened"] is True and result["device"] == 3 and result["device_index"] == 3
    assert fake.query_calls == [(3, "input")]
    assert fake.input_calls == [{
        "device": 3,
        "samplerate": 16000,
        "channels": 1,
        "dtype": "float32",
        "blocksize": 3200,
    }]
    assert fake.read_requests == [3200, 3200, 1600]
    assert result["frames"] == 8000 and result["capture_seconds"] == 0.5
    assert abs(result["rms_dbfs"] - (-6.02)) < 0.01
    assert result["peak"] == pytest.approx(0.5, abs=1e-6)
    _assert_no_audio_payload(result, tmp_path)


@pytest.mark.parametrize(
    ("fail", "expected_error"),
    [
        ("query", "PermissionError: microphone permission denied"),
        ("enter", "PermissionError: microphone permission denied"),
        ("read", "RuntimeError: stream read failed"),
    ],
)
def test_probe_microphone_fake_failure_is_typed_stats_only_without_partial_samples(
    fail, expected_error, monkeypatch, tmp_path
):
    fake = _fake_sounddevice(value=0.25, fail=fail, fail_on_read=2)
    monkeypatch.setitem(sys.modules, "sounddevice", fake)
    monkeypatch.chdir(tmp_path)
    result = probe_microphone(seconds=0.5)
    assert result["opened"] is False
    assert result["raw_audio_saved"] is False
    assert result["error"] == expected_error
    # Even the read-failure path (one block was read into a local list) returns
    # no partial samples and no frame/RMS/peak statistics.
    for key in ("frames", "rms_dbfs", "peak", "capture_seconds"):
        assert key not in result
    _assert_no_audio_payload(result, tmp_path)
    if fail == "query":
        assert fake.input_calls == [] and fake.read_requests == []
    elif fail == "enter":
        assert len(fake.input_calls) == 1 and fake.read_requests == []
        assert fake.streams[0].closed is False  # __enter__ raised; never opened
    else:
        assert fake.read_requests == [1600, 1600]  # failed on the second block
        assert fake.exited == 1 and fake.streams[0].closed is True


def test_run_microphone_fake_device_with_fake_worker_streams_to_final_without_saving_audio(monkeypatch, tmp_path):
    """fake sounddevice -> microphone_chunks -> LocalAudioWorker -> VAD/ASR/gate.

    Backend/VAD are clearly fake (LengthBackend + EnergyVad). The injected PCM
    is a synthetic 800 ms tone + 600 ms silence; no physical microphone is used.
    """
    from local_audio.cli import run_microphone

    audio = np.concatenate([tone(800), silence(600)])
    assert len(audio) == 22400
    fake = fake_sounddevice(pcm=audio)
    monkeypatch.setitem(sys.modules, "sounddevice", fake)
    monkeypatch.chdir(tmp_path)
    clock = ManualClock(1_000_000)
    worker = make_worker(
        clock, backend=LengthBackend(), admission_open=False, max_pending=2,
        partial_interval_ms=200, partial_min_audio_ms=200,
    )
    source = SourceInfo("microphone_chunks", "fake-sounddevice:synthetic-tone", 16000, 1, "monotonic_us", False)
    worker.source = source
    worker.pipeline.source = source
    worker.bridge.source = source
    events, results, wall_ms, capture = run_microphone(worker, seconds=1.4, chunk_ms=100)
    assert fake.input_calls == [{
        "device": None, "samplerate": 16000, "channels": 1, "dtype": "float32", "blocksize": 1600,
    }]
    assert fake.read_requests == [1600] * 14
    assert fake.cursor == 22400 and fake.entered == 1 and fake.exited == 1
    assert fake.streams[0].closed is True
    assert capture == {"frames": 22400, "chunks": 14, "requested_seconds": 1.4, "capture_seconds": 1.4}
    assert wall_ms > 0
    partials = [e for e in events if e.kind == "partial"]
    finals = [e for e in events if e.kind == "final"]
    assert len(finals) == 1 and len(partials) >= 2
    assert finals[0].text.startswith("final ")
    assert [p.revision for p in partials] == list(range(1, len(partials) + 1))
    assert finals[0].revision == len(partials) + 1
    assert all(e.source.kind == "microphone_chunks" and e.source.id == source.id and not e.source.paced for e in events)
    assert all(e.backend.asr == "fake-length-asr" and e.backend.vad == "energy_rms" for e in events)
    assert results[0].ack.kind == "Queued" and results[-1].ack.kind == "Finalized"
    assert all(r.ack.queue_len == 1 for r in results)
    assert worker.host.dispatched == [] and worker.host.pending_ids() == [1001]
    worker.host.set_admission(True)
    assert worker.host.try_admit_front(clock()) == ("started", 1)
    assert worker.host.dispatched[0].text == finals[0].text
    stats = worker.stats()
    assert stats["source"]["kind"] == "microphone_chunks"
    assert stats["pipeline"]["samples_ingested"] == 22400 and stats["pipeline"]["final_events"] == 1
    assert stats["queue"]["current_len"] == 0 and stats["queue"]["max_len_observed"] == 1
    assert stats["host"]["expired_pending"] == 0 and stats["host"]["dispatched_requests"] == 1
    assert list(tmp_path.iterdir()) == []  # no raw audio or other file was written


def test_run_microphone_cli_fake_device_outputs_only_events_stats_and_summary(monkeypatch, tmp_path, capsys):
    """CLI flags and output files, using fake sounddevice + fake backend explicitly labeled."""
    import local_audio.cli as cli

    audio = np.concatenate([tone(800), silence(600)])
    fake = fake_sounddevice(pcm=audio)
    monkeypatch.setitem(sys.modules, "sounddevice", fake)
    monkeypatch.chdir(tmp_path)
    clock = ManualClock(1_000_000)
    worker = make_worker(
        clock, admission_open=False, partial_interval_ms=200, partial_min_audio_ms=200,
        max_queue=8, max_pending=8, ttl_partial_us=5_000_000, ttl_final_us=10_000_000,
    )
    monkeypatch.setattr(cli, "_build_worker", lambda args: worker)
    jsonl_path = tmp_path / "events.jsonl"
    stats_path = tmp_path / "stats.json"
    summary_path = tmp_path / "summary.json"
    label = "unit-test fake LengthBackend + fake sounddevice synthetic tone; not real inference"
    rc = cli.main([
        "run-microphone", "--asr", "sherpa", "--device", "cpu", "--cache-dir", "unused",
        "--vad", "energy", "--energy-threshold", "0.02",
        "--seconds", "1.4", "--chunk-ms", "100",
        "--partial-interval-ms", "200", "--partial-min-audio-ms", "200",
        "--ttl-partial-ms", "5000", "--ttl-final-ms", "10000",
        "--max-queue", "8", "--max-pending", "8", "--admission", "closed",
        "--barge-in", "none", "--provenance", label,
        "--jsonl-out", str(jsonl_path), "--stats-out", str(stats_path), "--summary-out", str(summary_path),
    ])
    captured = capsys.readouterr()
    assert rc == 0, (captured.out[-1200:], captured.err[-1200:])
    summary = json.loads(captured.out)
    source = summary["source"]
    assert source["id"] == "microphone:default" and source["kind"] == "microphone_chunks"
    assert source["device"] is None and source["raw_audio_saved"] is False
    assert source["source_frames"] == 22400 and source["processed_samples"] == 22400
    assert source["duration_us"] == 1_400_000 and source["chunks"] == 14
    assert source["requested_seconds"] == 1.4 and source["capture_seconds"] == 1.4
    assert source["provenance"] == label  # explicit caller assertion, not a hardware claim
    assert "sha256" not in source and "bytes" not in source
    assert summary["run"]["seconds"] == 1.4
    assert summary["run"]["input"] == "sounddevice.InputStream microphone_chunks"
    assert summary["run"]["pace"] is False
    assert summary["event_counts"] == {"partial": len(summary["partials"]), "final": 1}
    assert summary["event_counts"]["partial"] >= 2
    assert summary["results"][0]["ack_kind"] == "Queued"
    assert summary["results"][-1]["ack_kind"] == "Finalized"
    assert summary["admission_after_run"] == [{"outcome": "started", "round": 1, "reason": None}]
    assert len(summary["dispatched"]) == 1 and summary["dispatched"][0]["text"] == summary["finals"][0]["text"]
    assert summary["stats"]["asr"] == "fake-length-asr"  # fake backend is visible
    assert summary["stats"]["source"]["kind"] == "microphone_chunks"
    assert summary["stats"]["pipeline"]["samples_ingested"] == 22400
    assert summary["stats"]["queue"]["max_len_observed"] == 1 and summary["stats"]["queue"]["current_len"] == 0
    # Only the three requested JSON/JSONL output files exist; no WAV/PCM/raw audio.
    assert {p.name for p in tmp_path.iterdir()} == {"events.jsonl", "stats.json", "summary.json"}
    assert json.loads(summary_path.read_text(encoding="utf-8")) == summary
    assert json.loads(stats_path.read_text(encoding="utf-8")) == summary["stats"]
    records = [json.loads(line) for line in jsonl_path.read_text(encoding="utf-8").splitlines() if line.strip()]
    assert records and {r["record"] for r in records} <= {"transcript", "bridge"}
    transcripts = [r for r in records if r["record"] == "transcript"]
    assert len(transcripts) == len(summary["partials"]) + len(summary["finals"])
    assert all(r["source"]["kind"] == "microphone_chunks" for r in transcripts)
    assert all(r.get("source", {}).get("paced") is False for r in transcripts if "source" in r)
    # None of the serialized artifacts contains sample arrays or raw PCM keys.
    for blob in (captured.out, summary_path.read_text(encoding="utf-8"), jsonl_path.read_text(encoding="utf-8")):
        assert '"raw_audio_saved": true' not in blob
    assert fake.read_requests == [1600] * 14 and fake.cursor == 22400 and fake.exited == 1


@pytest.mark.parametrize(
    ("fail", "expected_code"),
    [("enter", "microphone_open_failed"), ("read", "microphone_read_failed")],
)
def test_run_microphone_cli_device_failure_is_typed_nonzero_without_fallback(
    fail, expected_code, monkeypatch, tmp_path, capsys
):
    import local_audio.cli as cli

    fake = fake_sounddevice(fail=fail, fail_on_read=2)
    monkeypatch.setitem(sys.modules, "sounddevice", fake)
    monkeypatch.chdir(tmp_path)
    clock = ManualClock(1_000_000)
    worker = make_worker(clock, admission_open=False, partial_interval_ms=200, partial_min_audio_ms=200)
    monkeypatch.setattr(cli, "_build_worker", lambda args: worker)
    fallback_calls = []

    def forbidden_fallback(*args, **kwargs):
        fallback_calls.append(1)
        raise AssertionError("WAV/synthetic fallback must not be called")

    monkeypatch.setattr(cli, "read_wav_pcm16", forbidden_fallback)
    rc = cli.main([
        "run-microphone", "--asr", "sherpa", "--device", "cpu", "--cache-dir", "unused",
        "--vad", "energy", "--seconds", "0.5", "--chunk-ms", "100",
        "--partial-interval-ms", "200", "--partial-min-audio-ms", "200", "--admission", "closed",
        "--jsonl-out", str(tmp_path / "events.jsonl"), "--stats-out", str(tmp_path / "stats.json"),
        "--summary-out", str(tmp_path / "summary.json"),
    ])
    captured = capsys.readouterr()
    assert rc == 5
    assert fallback_calls == []
    error = json.loads(captured.out)
    assert error["event"] == "error" and error["error"] == "microphone_error"
    assert error["code"] == expected_code
    assert error["message"].find("no fallback") >= 0
    assert error["details"]["error"].startswith("PermissionError: " if fail == "enter" else "RuntimeError: ")
    assert not any(k in error["details"] for k in ("samples", "pcm", "audio", "chunk"))
    # No success summary/JSONL/stats file exists after a device failure.
    assert list(tmp_path.iterdir()) == []
    assert worker.host.events == [] and worker.host.dispatched == []
    assert worker.stats()["pipeline"]["partial_events"] == 0 and worker.stats()["pipeline"]["final_events"] == 0
    if fail == "enter":
        assert fake.read_requests == [] and fake.entered == 1 and fake.exited == 0
        assert fake.streams[0].closed is False
    else:
        assert fake.read_requests == [1600, 1600]
        assert fake.exited == 1 and fake.streams[0].closed is True


def test_microphone_chunks_typed_validation_limits_and_empty_read(monkeypatch):
    bad_cases = [
        ({"seconds": 0}, "invalid_capture_duration"),
        ({"seconds": -1}, "invalid_capture_duration"),
        ({"seconds": float("nan")}, "invalid_capture_duration"),
        ({"seconds": True}, "invalid_capture_duration"),
        ({"seconds": 60.01}, "capture_duration_too_long"),
        ({"seconds": 0.1, "chunk_ms": 0}, "invalid_chunk_ms"),
        ({"seconds": 0.1, "chunk_ms": True}, "invalid_chunk_ms"),
        ({"seconds": 0.1, "sample_rate_hz": 0}, "invalid_sample_rate"),
        ({"seconds": 0.01, "sample_rate_hz": 10}, "invalid_capture_duration"),
    ]
    for kwargs, code in bad_cases:
        with pytest.raises(MicrophoneError) as info:
            list(microphone_chunks(**kwargs))
        assert info.value.code == code, (kwargs, info.value.code)
        blob = json.dumps(info.value.to_dict())
        assert "invalid_capture" in blob or "too_long" in blob or "invalid_chunk" in blob or "invalid_sample" in blob
    # Empty reads stop with a typed error instead of spinning or substituting audio.
    fake = fake_sounddevice(fail="empty")
    monkeypatch.setitem(sys.modules, "sounddevice", fake)
    with pytest.raises(MicrophoneError) as info:
        list(microphone_chunks(seconds=0.1, chunk_ms=100))
    assert info.value.code == "microphone_read_empty"
    assert fake.read_requests == [1600] and fake.exited == 1
    # Device open and read failures from the helper itself are typed, no fallback.
    for fail, code in [("enter", "microphone_open_failed"), ("read", "microphone_read_failed")]:
        fake = fake_sounddevice(fail=fail, fail_on_read=1)
        monkeypatch.setitem(sys.modules, "sounddevice", fake)
        with pytest.raises(MicrophoneError) as info:
            list(microphone_chunks(seconds=0.1, chunk_ms=100))
        assert info.value.code == code
        assert info.value.to_dict()["error"] == "microphone_error"
        assert json.dumps(info.value.to_dict())