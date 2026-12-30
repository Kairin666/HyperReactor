"""Optional lazy WASAPI loopback capture via soundcard (not a default dependency).

`soundcard` and `winsound` are imported only inside capture/probe functions.
No real hardware is touched at import time; default unit tests inject fake
soundcard/winsound modules. Failures raise typed LoopbackError (subclass of
MicrophoneError, error_kind="loopback_error") with no fallback to WAV, synthetic
audio or the physical microphone. Raw samples are only yielded in memory to the
worker; they are never saved, printed or included in result metadata.
"""

from __future__ import annotations

import math
import os
from typing import Any, Iterator, Optional

import numpy as np

from .audio import MAX_MICROPHONE_SECONDS, TARGET_RATE, MicrophoneError, _stats_for_float_samples


class LoopbackError(MicrophoneError):
    """Typed optional-WASAPI-loopback failure (no fallback, no raw samples)."""

    error_kind = "loopback_error"


def _validate_loopback_args(seconds: float, chunk_ms: int, sample_rate_hz: int) -> tuple[int, int]:
    if (
        isinstance(seconds, bool)
        or not isinstance(seconds, (int, float))
        or not math.isfinite(float(seconds))
        or float(seconds) <= 0
    ):
        raise LoopbackError("invalid_capture_duration", "seconds must be a positive finite number", {"seconds": seconds})
    if float(seconds) > MAX_MICROPHONE_SECONDS:
        raise LoopbackError(
            "capture_duration_too_long",
            "timed loopback capture exceeds the local limit; pass a shorter seconds value",
            {"seconds": float(seconds), "max_seconds": MAX_MICROPHONE_SECONDS},
        )
    if isinstance(chunk_ms, bool) or not isinstance(chunk_ms, int) or chunk_ms <= 0:
        raise LoopbackError("invalid_chunk_ms", "chunk_ms must be a positive integer", {"chunk_ms": chunk_ms})
    if isinstance(sample_rate_hz, bool) or not isinstance(sample_rate_hz, int) or sample_rate_hz <= 0:
        raise LoopbackError("invalid_sample_rate", "sample_rate_hz must be a positive integer", {"sample_rate_hz": sample_rate_hz})
    blocksize = max(1, int(sample_rate_hz * chunk_ms // 1000))
    total = int(round(sample_rate_hz * float(seconds)))
    if total <= 0:
        raise LoopbackError("invalid_capture_duration", "seconds yields zero capture frames", {"seconds": float(seconds)})
    return blocksize, total


def loopback_chunks(
    *,
    seconds: float = 5.0,
    chunk_ms: int = 100,
    sample_rate_hz: int = TARGET_RATE,
    play_wav: Optional[str] = None,
) -> Iterator[np.ndarray]:
    """Yield bounded mono float32 chunks from the default speaker WASAPI loopback.

    Lazily imports soundcard. If play_wav is supplied, lazily imports winsound,
    starts asynchronous playback after the recorder opens, and stops it in
    finally. The WAV is a synthetic/public playback source for testing, never
    an ASR fallback. Failures raise LoopbackError with typed codes:
    invalid_capture_duration, capture_duration_too_long, invalid_chunk_ms,
    invalid_sample_rate, soundcard_unavailable, loopback_playback_unavailable,
    loopback_playback_file_missing, loopback_device_unavailable,
    loopback_open_failed, loopback_playback_failed, loopback_read_failed,
    loopback_read_empty. No physical-microphone/WAV/synthetic fallback is used.
    """
    blocksize, total = _validate_loopback_args(seconds, chunk_ms, sample_rate_hz)
    try:
        import soundcard as sc
    except Exception as error:
        raise LoopbackError(
            "soundcard_unavailable",
            "soundcard is required for optional WASAPI loopback capture; no fallback input is attempted",
            {"error": type(error).__name__ + ": " + str(error)[:200]},
        ) from error
    winsound_mod: Any = None
    if play_wav is not None:
        try:
            import winsound as winsound_mod
        except Exception as error:
            raise LoopbackError(
                "loopback_playback_unavailable",
                "winsound is unavailable; cannot play a synthetic WAV for loopback capture; no fallback is attempted",
                {"error": type(error).__name__ + ": " + str(error)[:200]},
            ) from error
        if not isinstance(play_wav, str) or not os.path.isfile(play_wav):
            raise LoopbackError(
                "loopback_playback_file_missing",
                "play_wav must be an existing WAV file; no fallback playback is attempted",
                {"play_wav_name": os.path.basename(str(play_wav))[:120]},
            )
    try:
        speaker = sc.default_speaker()
    except Exception as error:
        raise LoopbackError(
            "loopback_device_unavailable",
            "default speaker query failed; WASAPI loopback is unavailable and no fallback is attempted",
            {"error": type(error).__name__ + ": " + str(error)[:200]},
        ) from error
    if speaker is None or getattr(speaker, "id", None) is None:
        raise LoopbackError(
            "loopback_device_unavailable",
            "no default speaker endpoint is available for WASAPI loopback; no fallback is attempted",
            {},
        )
    try:
        mic = sc.get_microphone(id=str(speaker.id), include_loopback=True)
    except Exception as error:
        raise LoopbackError(
            "loopback_device_unavailable",
            "default speaker did not expose a WASAPI loopback endpoint; no fallback is attempted",
            {"error": type(error).__name__ + ": " + str(error)[:200]},
        ) from error
    if mic is None or bool(getattr(mic, "isloopback", False)) is not True:
        raise LoopbackError(
            "loopback_device_unavailable",
            "the resolved endpoint is not a WASAPI loopback microphone; refusing a physical-microphone fallback",
            {},
        )
    try:
        recorder = mic.recorder(samplerate=sample_rate_hz, channels=2, blocksize=blocksize)
    except Exception as error:
        raise LoopbackError(
            "loopback_open_failed",
            "WASAPI loopback recorder could not be created; no fallback is attempted",
            {"error": type(error).__name__ + ": " + str(error)[:200]},
        ) from error
    playback_started = False
    try:
        with recorder as rec:
            if play_wav is not None:
                try:
                    winsound_mod.PlaySound(play_wav, winsound_mod.SND_FILENAME | winsound_mod.SND_ASYNC)
                    playback_started = True
                except Exception as error:
                    raise LoopbackError(
                        "loopback_playback_failed",
                        "winsound could not start synthetic WAV playback; capture stops with no fallback",
                        {"play_wav_name": os.path.basename(str(play_wav))[:120], "error": type(error).__name__ + ": " + str(error)[:200]},
                    ) from error
            emitted = 0
            while emitted < total:
                count = min(blocksize, total - emitted)
                try:
                    data = rec.record(count)
                except Exception as error:
                    raise LoopbackError(
                        "loopback_read_failed",
                        "WASAPI loopback record failed; partial audio is discarded and no fallback is attempted",
                        {"frames_requested": count, "frames_emitted_before_failure": emitted, "error": type(error).__name__ + ": " + str(error)[:200]},
                    ) from error
                try:
                    arr = np.asarray(data, dtype=np.float32)
                    if arr.ndim == 1:
                        mono = arr[:count]
                    elif arr.ndim == 2:
                        mono = arr[:count, :].mean(axis=1)
                    else:
                        raise ValueError("unexpected_block_ndim")
                except Exception as error:
                    raise LoopbackError(
                        "loopback_read_failed",
                        "WASAPI loopback read returned an invalid sample block",
                        {"frames_requested": count, "frames_emitted_before_failure": emitted, "error": type(error).__name__ + ": " + str(error)[:200]},
                    ) from error
                if len(mono) == 0:
                    raise LoopbackError(
                        "loopback_read_empty",
                        "WASAPI loopback returned no frames; stopping instead of looping or falling back",
                        {"frames_requested": count, "frames_emitted_before_failure": emitted},
                    )
                emitted += len(mono)
                yield np.ascontiguousarray(mono, dtype=np.float32)
    except LoopbackError:
        raise
    except Exception as error:
        raise LoopbackError(
            "loopback_open_failed",
            "WASAPI loopback recorder could not be opened; no fallback is attempted",
            {"error": type(error).__name__ + ": " + str(error)[:240]},
        ) from error
    finally:
        if playback_started:
            try:
                winsound_mod.PlaySound(None, winsound_mod.SND_PURGE)
            except Exception:
                pass


def probe_loopback(*, seconds: float = 1.0, chunk_ms: int = 100, play_wav: Optional[str] = None) -> dict[str, Any]:
    """Stats-only optional WASAPI loopback probe; never saves/returns raw samples."""
    result: dict[str, Any] = {
        "input_source": "wasapi_loopback",
        "opened": False,
        "requested_seconds": seconds,
        "chunk_ms": chunk_ms,
        "raw_audio_saved": False,
        "error": None,
    }
    try:
        chunks = list(loopback_chunks(seconds=seconds, chunk_ms=chunk_ms, play_wav=play_wav))
        samples = np.concatenate(chunks) if chunks else np.zeros(0, dtype=np.float32)
        result["opened"] = True
        result["capture_seconds"] = round(len(samples) / TARGET_RATE, 4)
        result.update(_stats_for_float_samples(samples))
        result["raw_audio_saved"] = False
        result["note"] = "stats only; raw loopback audio is never saved or returned"
    except LoopbackError as error:
        result["opened"] = False
        result["error"] = error.to_dict()
        result["note"] = "typed failure; raw loopback audio is never saved or returned"
    return result
