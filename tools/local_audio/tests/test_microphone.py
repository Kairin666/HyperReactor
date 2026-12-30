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

from local_audio import probe_microphone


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
