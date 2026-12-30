"""Bounded local audio input helpers: WAV chunks, pacing, microphone probe.

WAV chunk replay is a real local WAV decoded to float32 mono at 16 kHz and
fed chunk-by-chunk.  Pacing sleeps to a monotonic schedule; the source label
says paced_wav_file_chunks, never microphone.  Only actual capture code uses
sounddevice; probe_microphone() returns statistics and never saves samples.
"""

from __future__ import annotations

import math
import time
import wave
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable, Iterator, Optional

import numpy as np

TARGET_RATE = 16000
# Keep local prototype inputs bounded; not a HyperReactor contract.
MAX_WAV_FILE_BYTES = 64 * 1024 * 1024
MAX_WAV_SECONDS = 60.0
MAX_MICROPHONE_SECONDS = 60.0


class MicrophoneError(RuntimeError):
    """Typed timed-microphone capture failure (no fallback, no raw samples)."""

    error_kind = "microphone_error"

    def __init__(self, code: str, message: str, details: Optional[dict[str, Any]] = None):
        super().__init__(message)
        self.code = str(code)
        self.message = str(message)
        self.details: dict[str, Any] = dict(details or {})

    def to_dict(self) -> dict[str, Any]:
        return {
            "event": "error",
            "error": self.error_kind,
            "code": self.code,
            "message": self.message,
            "details": dict(self.details),
        }


@dataclass(frozen=True)
class WavAudio:
    samples: np.ndarray  # float32 mono, [-1, 1]
    source_rate_hz: int
    source_channels: int
    source_frames: int
    source_bytes: int
    source_id: str

    @property
    def sample_rate_hz(self) -> int:
        return TARGET_RATE

    @property
    def duration_us(self) -> int:
        return int(round(len(self.samples) * 1_000_000 / TARGET_RATE))


def resample_linear(samples: np.ndarray, source_rate: int, target_rate: int = TARGET_RATE) -> np.ndarray:
    """Deterministic linear-interpolation resampler (prototype quality only)."""
    if source_rate == target_rate:
        return np.asarray(samples, dtype=np.float32)
    if len(samples) == 0:
        return np.zeros(0, dtype=np.float32)
    n_out = int(round(len(samples) * target_rate / source_rate))
    if n_out <= 0:
        return np.zeros(0, dtype=np.float32)
    src_pos = np.arange(n_out, dtype=np.float64) * (source_rate / target_rate)
    out = np.interp(src_pos, np.arange(len(samples), dtype=np.float64), samples.astype(np.float64))
    return out.astype(np.float32)


def read_wav_pcm16(path: str | Path, *, target_rate: int = TARGET_RATE) -> WavAudio:
    """Read a PCM16 WAV file to float32 mono at target_rate (16 kHz default).

    Supports classic PCM16 mono/stereo; downmixes by arithmetic mean and uses
    deterministic linear resampling if the rate differs.  Rejects other
    sample widths, empty audio, oversize local files and >MAX_WAV_SECONDS.
    """
    p = Path(path)
    size = p.stat().st_size
    if size > MAX_WAV_FILE_BYTES:
        raise ValueError("wav_file_too_large")
    with wave.open(str(p), "rb") as w:
        channels = w.getnchannels()
        width = w.getsampwidth()
        rate = w.getframerate()
        frames = w.getnframes()
        compression = w.getcomptype()
        raw = w.readframes(frames)
    if compression != "NONE" or width != 2:
        raise ValueError("unsupported_wav_format")
    if channels < 1 or channels > 8:
        raise ValueError("unsupported_wav_channels")
    if rate <= 0 or frames <= 0:
        raise ValueError("empty_wav")
    if frames / rate > MAX_WAV_SECONDS:
        raise ValueError("wav_too_long")
    if len(raw) != frames * channels * 2:
        raise ValueError("truncated_wav")
    pcm = np.frombuffer(raw, dtype="<i2").astype(np.float32) / 32768.0
    if channels > 1:
        pcm = pcm.reshape(-1, channels).mean(axis=1)
    samples = resample_linear(pcm, rate, target_rate)
    return WavAudio(
        samples=np.ascontiguousarray(samples, dtype=np.float32),
        source_rate_hz=rate,
        source_channels=channels,
        source_frames=frames,
        source_bytes=size,
        source_id=p.name,
    )


def chunk_samples(samples: np.ndarray, chunk_size: int) -> Iterator[np.ndarray]:
    if chunk_size <= 0:
        raise ValueError("chunk_size must be positive")
    for start in range(0, len(samples), chunk_size):
        yield np.asarray(samples[start : start + chunk_size], dtype=np.float32)


@dataclass(frozen=True)
class ChunkPlaybackStats:
    chunks: int
    samples: int
    elapsed_ms: float
    pacing_late_ms_max: float


def paced_chunks(
    samples: np.ndarray,
    *,
    sample_rate_hz: int = TARGET_RATE,
    chunk_ms: int = 100,
    pace: bool = False,
    monotonic: Callable[[], float] = time.monotonic,
    sleep: Callable[[float], None] = time.sleep,
) -> Iterator[np.ndarray]:
    """Yield real chunks; with pace=True wait to a monotonic wall schedule.

    This is a replay pacer, not a real-time audio device: OS scheduling can
    delay chunks.  Chunk boundaries remain sample-exact.
    """
    chunk_size = max(1, int(sample_rate_hz * chunk_ms // 1000))
    start = monotonic()
    emitted = 0
    for index, chunk in enumerate(chunk_samples(samples, chunk_size)):
        if pace:
            due = start + (emitted / sample_rate_hz)
            delay = due - monotonic()
            if delay > 0:
                sleep(delay)
        emitted += len(chunk)
        yield chunk


def _stats_for_float_samples(samples: np.ndarray) -> dict[str, Any]:
    if len(samples) == 0:
        return {"frames": 0, "rms_dbfs": None, "peak": 0.0}
    peak = float(np.max(np.abs(samples)))
    rms = float(np.sqrt(np.mean(np.square(samples, dtype=np.float64))))
    rms_dbfs = 20.0 * math.log10(rms) if rms > 0 else None
    return {
        "frames": int(len(samples)),
        "rms_dbfs": None if rms_dbfs is None else round(rms_dbfs, 2),
        "peak": round(peak, 5),
    }


def probe_microphone(
    *,
    device: Optional[int] = None,
    sample_rate_hz: int = TARGET_RATE,
    seconds: float = 0.5,
    blocksize: int = 1600,
) -> dict[str, Any]:
    """Try to open a real input stream, capture briefly, return only stats.

    No raw audio is written to disk, logged, or returned.  An unavailable
    device/privacy denial is returned as typed opened=False; the caller must
    not treat it as a successful capture.  This function never plays audio.
    """
    result: dict[str, Any] = {
        "opened": False,
        "device": device,
        "device_name": None,
        "hostapi": None,
        "requested_sample_rate_hz": sample_rate_hz,
        "error": None,
        # Explicit on the opened=False/error path too: no samples are ever
        # written, returned or logged by this function.
        "raw_audio_saved": False,
    }
    try:
        import sounddevice as sd  # imported lazily; optional outside capture

        result["sounddevice_version"] = sd.__version__
        info = sd.query_devices(device, "input") if device is not None else sd.query_devices(kind="input")
        result["device_index"] = sd.default.device[0] if device is None else device
        result["device_name"] = str(info["name"])
        result["hostapi"] = int(info["hostapi"])
        result["max_input_channels"] = int(info["max_input_channels"])
        result["default_samplerate_hz"] = float(info["default_samplerate"])
        frames_target = max(1, int(round(sample_rate_hz * seconds)))
        captured = []
        with sd.InputStream(
            device=device,
            samplerate=sample_rate_hz,
            channels=1,
            dtype="float32",
            blocksize=blocksize,
        ) as stream:
            result["opened"] = True
            remaining = frames_target
            while remaining > 0:
                count = min(blocksize, remaining)
                data, overflowed = stream.read(count)
                flat = np.asarray(data, dtype=np.float32).reshape(-1)
                captured.append(flat[:count])
                remaining -= len(flat[:count])
                if overflowed:
                    result["overflowed"] = True
        all_samples = np.concatenate(captured) if captured else np.zeros(0, dtype=np.float32)
        result["capture_seconds"] = round(len(all_samples) / sample_rate_hz, 4)
        result.update(_stats_for_float_samples(all_samples))
        result["raw_audio_saved"] = False
    except Exception as error:  # typed boundary: never fail open or leak samples
        result["opened"] = False
        result["error"] = type(error).__name__ + ": " + str(error)[:240]
    return result


def microphone_chunks(
    *,
    device: Optional[int] = None,
    sample_rate_hz: int = TARGET_RATE,
    chunk_ms: int = 100,
    seconds: float = 2.0,
) -> Iterator[np.ndarray]:
    """Yield bounded microphone chunks (float32 mono) or raise a typed error.

    Uses a real sounddevice InputStream; there is no fallback to WAV, files,
    synthetic samples or silence. Raw chunks are only yielded in memory to
    the caller (the run-microphone CLI sends them to the VAD/ASR worker and
    never writes/prints/logs them). Failures raise MicrophoneError with code
    invalid_capture_duration / capture_duration_too_long / invalid_chunk_ms /
    invalid_sample_rate / sounddevice_unavailable / microphone_open_failed /
    microphone_read_failed / microphone_read_empty; errors never carry samples.
    """
    if (
        isinstance(seconds, bool)
        or not isinstance(seconds, (int, float))
        or not math.isfinite(float(seconds))
        or float(seconds) <= 0
    ):
        raise MicrophoneError("invalid_capture_duration", "seconds must be a positive finite number", {"seconds": seconds})
    if float(seconds) > MAX_MICROPHONE_SECONDS:
        raise MicrophoneError(
            "capture_duration_too_long",
            "timed microphone capture exceeds the local limit; pass a shorter seconds value",
            {"seconds": float(seconds), "max_seconds": MAX_MICROPHONE_SECONDS},
        )
    if isinstance(chunk_ms, bool) or not isinstance(chunk_ms, int) or chunk_ms <= 0:
        raise MicrophoneError("invalid_chunk_ms", "chunk_ms must be a positive integer", {"chunk_ms": chunk_ms})
    if isinstance(sample_rate_hz, bool) or not isinstance(sample_rate_hz, int) or sample_rate_hz <= 0:
        raise MicrophoneError("invalid_sample_rate", "sample_rate_hz must be a positive integer", {"sample_rate_hz": sample_rate_hz})
    blocksize = max(1, int(sample_rate_hz * chunk_ms // 1000))
    total = int(round(sample_rate_hz * float(seconds)))
    if total <= 0:
        raise MicrophoneError("invalid_capture_duration", "seconds yields zero capture frames", {"seconds": float(seconds)})
    try:
        import sounddevice as sd
    except Exception as error:  # optional dependency; never pretend a device opened
        raise MicrophoneError(
            "sounddevice_unavailable",
            "sounddevice could not be imported; no fallback input is attempted",
            {"error": type(error).__name__ + ": " + str(error)[:200]},
        ) from error
    try:
        with sd.InputStream(
            device=device,
            samplerate=sample_rate_hz,
            channels=1,
            dtype="float32",
            blocksize=blocksize,
        ) as stream:
            emitted = 0
            while emitted < total:
                count = min(blocksize, total - emitted)
                try:
                    data, _ = stream.read(count)
                except Exception as error:
                    raise MicrophoneError(
                        "microphone_read_failed",
                        "microphone InputStream.read failed; partial audio is discarded and no fallback is attempted",
                        {
                            "frames_requested": count,
                            "frames_emitted_before_failure": emitted,
                            "error": type(error).__name__ + ": " + str(error)[:200],
                        },
                    ) from error
                try:
                    flat = np.asarray(data, dtype=np.float32).reshape(-1)[:count]
                except Exception as error:
                    raise MicrophoneError(
                        "microphone_read_failed",
                        "microphone read returned an invalid sample block",
                        {
                            "frames_requested": count,
                            "frames_emitted_before_failure": emitted,
                            "error": type(error).__name__ + ": " + str(error)[:200],
                        },
                    ) from error
                if len(flat) == 0:
                    raise MicrophoneError(
                        "microphone_read_empty",
                        "microphone InputStream.read returned no frames; stopping instead of looping or falling back",
                        {"frames_requested": count, "frames_emitted_before_failure": emitted},
                    )
                emitted += len(flat)
                yield flat
    except MicrophoneError:
        raise
    except Exception as error:
        raise MicrophoneError(
            "microphone_open_failed",
            "microphone InputStream could not be opened; no fallback input is attempted",
            {
                "device": device,
                "requested_sample_rate_hz": sample_rate_hz,
                "error": type(error).__name__ + ": " + str(error)[:240],
            },
        ) from error
