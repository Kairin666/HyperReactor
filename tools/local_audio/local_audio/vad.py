"""Local VAD adapters with one small frame-stream interface.

SileroVad wraps the real silero_vad.onnx model through sherpa-onnx's
VoiceActivityDetector (CPU execution, 512-sample frames at 16 kHz).
EnergyVad is a deterministic RMS detector for unit tests and no-model
environments; it is not a learned VAD and must not be presented as one.

Interface:
  accept_frame(frame) -> None
  current_speech() -> (start_sample_index, samples) | None  while active
  pop_finished() -> (start_sample_index, samples) | None     once per segment
  flush() -> None
"""

from __future__ import annotations

from collections import deque
from typing import Any, Optional

import numpy as np

FRAME_SIZE = 512
SAMPLE_RATE = 16000


class SileroVad:
    """Real Silero VAD (v4/v5 ONNX) through sherpa-onnx, CPU only."""

    name = "silero_vad_onnx"
    model_id = "silero_vad.onnx"

    def __init__(
        self,
        model_path: str,
        *,
        threshold: float = 0.5,
        min_silence_duration: float = 0.25,
        min_speech_duration: float = 0.15,
        max_speech_duration: float = 20.0,
        window_size: int = FRAME_SIZE,
        sample_rate: int = SAMPLE_RATE,
        num_threads: int = 1,
        buffer_size_in_seconds: int = 120,
        provider: str = "cpu",
    ):
        if sample_rate != SAMPLE_RATE:
            raise ValueError("silero_vad_requires_16khz")
        if provider != "cpu":
            # sherpa-onnx PyPI wheel used here is the CPU build.  Never
            # pretend a CUDA provider ran; reject explicitly.
            raise ValueError("silero_vad_provider_unavailable")
        import sherpa_onnx

        cfg = sherpa_onnx.VadModelConfig()
        cfg.silero_vad = sherpa_onnx.SileroVadModelConfig(
            model=model_path,
            threshold=float(threshold),
            min_silence_duration=float(min_silence_duration),
            min_speech_duration=float(min_speech_duration),
            window_size=int(window_size),
            max_speech_duration=float(max_speech_duration),
        )
        cfg.sample_rate = int(sample_rate)
        cfg.num_threads = int(num_threads)
        cfg.provider = "cpu"
        if not cfg.validate():
            raise ValueError("silero_vad_config_invalid")
        self._sherpa = sherpa_onnx
        self._vad = sherpa_onnx.VoiceActivityDetector(cfg, buffer_size_in_seconds=buffer_size_in_seconds)
        self.window_size = int(window_size)
        self.sample_rate = int(sample_rate)
        self.frames_accepted = 0
        self._closed = False

    def accept_frame(self, frame: np.ndarray) -> None:
        if self._closed:
            raise RuntimeError("vad_closed")
        frame = np.ascontiguousarray(frame, dtype=np.float32)
        if frame.ndim != 1 or len(frame) != self.window_size:
            raise ValueError("vad_frame_size_mismatch")
        self._vad.accept_waveform(frame)
        self.frames_accepted += 1

    def current_speech(self) -> Optional[tuple[int, np.ndarray]]:
        if not self._vad.is_speech_detected():
            return None
        seg = self._vad.current_segment
        return int(seg.start), np.asarray(seg.samples, dtype=np.float32).copy()

    def pop_finished(self) -> Optional[tuple[int, np.ndarray]]:
        if self._vad.empty():
            return None
        seg = self._vad.front
        start = int(seg.start)
        samples = np.asarray(seg.samples, dtype=np.float32).copy()
        self._vad.pop()
        return start, samples

    def flush(self) -> None:
        self._vad.flush()
        self._closed = True

    def info(self) -> dict[str, Any]:
        return {"vad": self.name, "model": self.model_id, "provider": "cpu", "window_size": self.window_size}


class EnergyVad:
    """Deterministic frame-energy VAD for tests (not a learned model)."""

    name = "energy_rms"
    model_id = "none"

    def __init__(
        self,
        *,
        frame_size: int = FRAME_SIZE,
        sample_rate: int = SAMPLE_RATE,
        threshold_rms: float = 0.02,
        min_speech_ms: int = 64,
        silence_hangover_ms: int = 256,
        pre_roll_ms: int = 64,
    ):
        self.window_size = int(frame_size)
        self.sample_rate = int(sample_rate)
        self.threshold_rms = float(threshold_rms)
        frame_ms = self.window_size * 1000.0 / self.sample_rate
        self.min_speech_frames = max(1, int(round(min_speech_ms / frame_ms)))
        self.hangover_frames = max(1, int(round(silence_hangover_ms / frame_ms)))
        self.pre_roll_frames = max(0, int(round(pre_roll_ms / frame_ms)))
        self._total = 0
        self._preroll: deque[tuple[int, np.ndarray, float]] = deque(maxlen=self.pre_roll_frames)
        self._pending = 0
        self._active = False
        self._active_start = 0
        self._active_frames: list[np.ndarray] = []
        self._silence = 0
        self._finished: deque[tuple[int, np.ndarray]] = deque()
        self._closed = False

    @staticmethod
    def _rms(frame: np.ndarray) -> float:
        return float(np.sqrt(np.mean(np.square(frame.astype(np.float32), dtype=np.float64))))

    def _finish_active(self) -> None:
        if not self._active_frames:
            self._active = False
            return
        joined = np.concatenate(self._active_frames)
        self._finished.append((self._active_start, joined))
        self._active = False
        self._active_frames = []
        self._silence = 0
        self._pending = 0

    def accept_frame(self, frame: np.ndarray) -> None:
        if self._closed:
            raise RuntimeError("vad_closed")
        frame = np.ascontiguousarray(frame, dtype=np.float32)
        if frame.ndim != 1 or len(frame) != self.window_size:
            raise ValueError("vad_frame_size_mismatch")
        start = self._total
        self._total += len(frame)
        rms = self._rms(frame)
        if not self._active:
            self._preroll.append((start, frame.copy(), rms))
            if rms >= self.threshold_rms:
                self._pending += 1
            else:
                self._pending = 0
            if self._pending >= self.min_speech_frames:
                # Confirm speech; include pre-roll so word onsets are kept.
                self._active = True
                self._active_start = self._preroll[0][0]
                self._active_frames = [f for _, f, _ in self._preroll]
                self._preroll.clear()
                self._silence = 0
                self._pending = 0
        else:
            self._active_frames.append(frame.copy())
            if rms < self.threshold_rms:
                self._silence += 1
            else:
                self._silence = 0
            if self._silence >= self.hangover_frames:
                self._finish_active()

    def current_speech(self) -> Optional[tuple[int, np.ndarray]]:
        if not self._active or not self._active_frames:
            return None
        return self._active_start, np.concatenate(self._active_frames).astype(np.float32, copy=False)

    def pop_finished(self) -> Optional[tuple[int, np.ndarray]]:
        if not self._finished:
            return None
        return self._finished.popleft()

    def flush(self) -> None:
        if self._active:
            self._finish_active()
        self._preroll.clear()
        self._pending = 0
        self._closed = True

    def info(self) -> dict[str, Any]:
        return {"vad": self.name, "model": self.model_id, "threshold_rms": self.threshold_rms}
