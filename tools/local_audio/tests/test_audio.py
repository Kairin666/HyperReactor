import math
import wave

import numpy as np
import pytest

from local_audio import EnergyVad, paced_chunks, read_wav_pcm16
from local_audio.audio import chunk_samples, resample_linear
from local_audio.vad import FRAME_SIZE


def write_pcm16(path, samples: np.ndarray, *, rate=16000, channels=1):
    raw = np.asarray(samples, dtype="<i2").tobytes()
    with wave.open(str(path), "wb") as w:
        w.setnchannels(channels)
        w.setsampwidth(2)
        w.setframerate(rate)
        w.writeframes(raw)


def test_read_wav_pcm16_mono_exact_scaling_and_metadata(tmp_path):
    src = np.array([-32768, -16384, -1, 0, 1, 8192, 16384, 32767], dtype="<i2")
    p = tmp_path / "mono.wav"
    write_pcm16(p, src)
    wav = read_wav_pcm16(p)
    assert wav.source_rate_hz == 16000 and wav.source_channels == 1
    assert wav.source_frames == len(src) and wav.source_bytes == p.stat().st_size
    assert wav.source_id == "mono.wav"
    assert len(wav.samples) == len(src) and wav.samples.dtype == np.float32
    assert np.array_equal(wav.samples, src.astype(np.float32) / 32768.0)
    assert wav.samples[0] == -1.0 and approx(wav.samples[-1], 32767 / 32768)
    assert wav.duration_us == round(len(src) * 1_000_000 / 16000)


def approx(a, b, eps=1e-6):
    return abs(float(a) - float(b)) <= eps


def test_read_wav_stereo_downmix_and_48k_resample(tmp_path):
    n = 4800
    left = (np.sin(2 * np.pi * 440 * np.arange(n) / 48000) * 12000).astype("<i2")
    right = (np.sin(2 * np.pi * 440 * np.arange(n) / 48000) * 4000).astype("<i2")
    interleaved = np.stack([left, right], axis=1).reshape(-1)
    p = tmp_path / "stereo48k.wav"
    write_pcm16(p, interleaved, rate=48000, channels=2)
    wav = read_wav_pcm16(p)
    assert wav.source_rate_hz == 48000 and wav.source_channels == 2
    assert len(wav.samples) == 1600, "4800 frames at 48 kHz -> 1600 at 16 kHz"
    expected = np.interp(
        np.arange(1600) * 3.0, np.arange(n), (left.astype(np.float64) + right) / 2 / 32768.0
    ).astype(np.float32)
    assert np.allclose(wav.samples, expected, atol=1e-6)
    assert np.abs(wav.samples).max() <= 1.0


def test_read_wav_rejects_unsupported_inputs(tmp_path):
    p8 = tmp_path / "u8.wav"
    with wave.open(str(p8), "wb") as w:
        w.setnchannels(1); w.setsampwidth(1); w.setframerate(16000); w.writeframes(bytes([128] * 160))
    with pytest.raises(ValueError, match="unsupported_wav_format"):
        read_wav_pcm16(p8)
    empty = tmp_path / "empty.wav"
    write_pcm16(empty, np.zeros(0, dtype="<i2"))
    with pytest.raises(ValueError, match="empty_wav"):
        read_wav_pcm16(empty)
    # 8 channels is the file reader bound here (channel count validation)
    with wave.open(str(tmp_path / "nine.wav"), "wb") as w:
        w.setnchannels(9); w.setsampwidth(2); w.setframerate(16000); w.writeframes(np.zeros(9 * 10, dtype="<i2").tobytes())
    with pytest.raises(ValueError, match="unsupported_wav_channels"):
        read_wav_pcm16(tmp_path / "nine.wav")


def test_chunking_is_sample_exact_and_pacing_uses_monotonic_schedule():
    samples = np.arange(10000, dtype=np.float32)
    chunks = list(chunk_samples(samples, 1600))
    assert [len(c) for c in chunks] == [1600, 1600, 1600, 1600, 1600, 1600, 400]
    assert np.array_equal(np.concatenate(chunks), samples)
    assert all(isinstance(c, np.ndarray) for c in chunks)
    with pytest.raises(ValueError):
        list(chunk_samples(samples, 0))
    # pacing: a fake monotonic clock + sleep records target wall waits
    now = [0.0]
    sleeps = []

    def fake_monotonic():
        return now[0]

    def fake_sleep(seconds):
        sleeps.append(round(seconds, 6))
        now[0] += seconds

    paced = list(paced_chunks(samples, sample_rate_hz=16000, chunk_ms=100, pace=True, monotonic=fake_monotonic, sleep=fake_sleep))
    assert np.array_equal(np.concatenate(paced), samples)
    assert len(paced) == 7
    # first chunk is immediate; subsequent due times follow samples/sample_rate
    assert len(sleeps) == 6
    assert sleeps[0] == pytest.approx(0.1, abs=1e-6)
    assert all(s > 0 for s in sleeps)
    assert now[0] == pytest.approx(0.6, abs=1e-5)


def test_energy_vad_finds_two_segments_pre_roll_and_hangover():
    sr = 16000
    audio = np.concatenate([
        np.zeros(512, dtype=np.float32),
        (0.3 * np.sin(2 * np.pi * 440 * np.arange(8000) / sr)).astype(np.float32),
        np.zeros(8000, dtype=np.float32),
        (0.3 * np.sin(2 * np.pi * 660 * np.arange(8000) / sr)).astype(np.float32),
        np.zeros(8000, dtype=np.float32),
    ])
    vad = EnergyVad(threshold_rms=0.02, min_speech_ms=64, silence_hangover_ms=256, pre_roll_ms=64)
    remainder = len(audio) % FRAME_SIZE
    if remainder:
        audio = np.concatenate([audio, np.zeros(FRAME_SIZE - remainder, dtype=np.float32)])
    frames = [audio[i : i + FRAME_SIZE] for i in range(0, len(audio), FRAME_SIZE)]
    finished = []
    seen_speech = 0
    for frame in frames:
        vad.accept_frame(frame)
        cur = vad.current_speech()
        if cur is not None:
            seen_speech += 1
            start, seg = cur
            assert len(seg) >= 0 and start % FRAME_SIZE == 0
        done = vad.pop_finished()
        if done is not None:
            finished.append(done)
    vad.flush()
    while True:
        done = vad.pop_finished()
        if done is None:
            break
        finished.append(done)
    assert seen_speech > 0 and len(finished) == 2
    for start, seg in finished:
        assert start >= 0 and len(seg) > 0
        assert start % FRAME_SIZE == 0
    (s1, seg1), (s2, seg2) = finished
    assert s1 < s2
    # first segment includes pre-roll and hangover around the 8000-sample tone
    assert s1 <= 512 and s1 + len(seg1) >= 512 + 8000
    assert s2 <= 512 + 8000 + 8000 and s2 + len(seg2) >= 512 + 8000 + 8000 + 8000
    # a fresh VAD yields no speech for silence and flush is empty
    quiet = EnergyVad(threshold_rms=0.02)
    for i in range(0, 4096, FRAME_SIZE):
        quiet.accept_frame(np.zeros(FRAME_SIZE, dtype=np.float32))
    quiet.flush()
    assert quiet.pop_finished() is None


def test_resample_linear_identity_and_length():
    x = np.linspace(-1, 1, 1000, dtype=np.float32)
    assert np.array_equal(resample_linear(x, 16000, 16000), x)
    y = resample_linear(x, 44100, 16000)
    assert abs(len(y) - round(1000 * 16000 / 44100)) <= 1
    assert y.dtype == np.float32
    assert len(resample_linear(np.zeros(0, dtype=np.float32), 48000, 16000)) == 0
