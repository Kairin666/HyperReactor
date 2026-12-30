"""Deterministic fake sounddevice module for microphone tests (never real hardware)."""

from __future__ import annotations

import types
from typing import Optional

import numpy as np


def fake_sounddevice(*, value: float = 0.25, pcm: Optional[np.ndarray] = None, fail: Optional[str] = None, fail_on_read: int = 2):
    """Build a module-like fake with query_devices/default/InputStream.

    pcm=None returns constant `value` blocks (for probe tests).  pcm=<float32
    1-D array> serves successive slices of that synthetic/injected signal and
    records mod.cursor (for run-microphone full-chain tests).  fail may be
    "query", "enter", "read" (raise on read number fail_on_read) or "empty".
    """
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
    mod.pcm = None if pcm is None else np.asarray(pcm, dtype=np.float32).reshape(-1)
    mod.cursor = 0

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
            if mod.fail == "empty":
                return np.zeros((0, 1), dtype=np.float32), False
            if mod.pcm is not None:
                n = min(frames, max(0, len(mod.pcm) - mod.cursor))
                block = np.array(mod.pcm[mod.cursor : mod.cursor + n], dtype=np.float32, copy=True)
                mod.cursor += int(block.size)
                return block.reshape(-1, 1), False
            return np.full((frames, 1), value, dtype=np.float32), False

    mod.query_devices = query_devices
    mod.InputStream = FakeInputStream
    return mod
