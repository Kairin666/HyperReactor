"""Local ASR backends with explicit device selection and GPU budget checks.

No backend falls back to CPU when CUDA was requested.  A CUDA failure, an
unavailable runtime, or a GPU budget refusal raises a typed AsrError before
any inference.  CPU is used only when the caller explicitly chooses
device="cpu" (for faster-whisper or the sherpa-onnx CPU wheel).

Measured in the external cache venv (Python 3.14.4):
  faster-whisper 1.2.1 + ctranslate2 4.9.5 on RTX 4060 Laptop 8 GB, tiny
  float16 CUDA; sherpa-onnx 2.0.4 streaming zipformer int8 CPU.
"""

from __future__ import annotations

import importlib.metadata
import math
import os
import subprocess
import sys
import threading
import time
from dataclasses import dataclass, field
from typing import Any, Optional

import numpy as np

TARGET_RATE = 16000

# Conservative pre-load requirements (MiB of additional VRAM).  Only tiny was
# measured here (~180-200 MiB load delta); larger values are deliberate
# conservative refusal thresholds, not measured footprints.
GPU_MIN_REQUIRED_MIB = {
    "tiny": 512,
    "tiny.en": 512,
    "base": 1024,
    "base.en": 1024,
    "small": 2048,
    "small.en": 2048,
    "medium": 3072,
    "medium.en": 3072,
}


class AsrError(Exception):
    """Typed ASR/device/budget error with a stable code and optional details."""

    def __init__(self, code: str, message: Optional[str] = None, details: Optional[dict[str, Any]] = None):
        super().__init__(message or code)
        self.code = code
        self.details = details or {}

    def to_dict(self) -> dict[str, Any]:
        return {"error": "asr_error", "code": self.code, "details": self.details}


class AsrUnavailable(AsrError):
    pass


class GpuBudgetExceeded(AsrError):
    pass


def required_gpu_mib_for_model(model_name: str) -> int:
    key = str(model_name).strip().lower()
    if key in GPU_MIN_REQUIRED_MIB:
        return GPU_MIN_REQUIRED_MIB[key]
    if "tiny" in key:
        return 512
    if "base" in key:
        return 1024
    if "small" in key or "medium" in key:
        return 2048
    return 2048


def query_gpu_memory_mib() -> Optional[dict[str, int]]:
    """Read whole-GPU used/total MiB via nvidia-smi, or None if unavailable.

    The delta around load is system-wide GPU memory change, not an isolated
    per-process accounting; other GPU clients running at the same time move
    the same number.  It is evidence for the single-worker run here and a
    coarse shared-GPU signal for co-residency measurements.
    """
    try:
        flags = 0
        if os.name == "nt":
            flags = getattr(subprocess, "CREATE_NO_WINDOW", 0)
        out = subprocess.check_output(
            ["nvidia-smi", "--query-gpu=memory.used,memory.total", "--format=csv,noheader,nounits"],
            text=True,
            timeout=10,
            creationflags=flags,
        )
        first = out.strip().splitlines()[0]
        used_s, total_s = [part.strip() for part in first.split(",")[:2]]
        used, total = int(float(used_s)), int(float(total_s))
        return {"used_mib": used, "total_mib": total, "free_mib": max(0, total - used)}
    except Exception:
        return None


def _version(package: str) -> Optional[str]:
    try:
        return importlib.metadata.version(package)
    except importlib.metadata.PackageNotFoundError:
        return None


def _percentile(sorted_values: list[float], fraction: float) -> Optional[float]:
    if not sorted_values:
        return None
    idx = min(len(sorted_values) - 1, max(0, int(math.ceil(fraction * len(sorted_values))) - 1))
    return sorted_values[idx]


def _latency_summary(values_ms: list[float], last: Optional[float]) -> dict[str, Any]:
    ordered = sorted(values_ms)
    return {
        "count": len(values_ms),
        "last_ms": None if last is None else round(last, 3),
        "mean_ms": None if not ordered else round(sum(ordered) / len(ordered), 3),
        "p50_ms": None if not ordered else round(_percentile(ordered, 0.50), 3),
        "p95_ms": None if not ordered else round(_percentile(ordered, 0.95), 3),
        "max_ms": None if not ordered else round(ordered[-1], 3),
    }


def _process_stats() -> dict[str, Any]:
    try:
        import psutil

        proc = psutil.Process()
        mem = proc.memory_info()
        cpu = proc.cpu_times()
        return {
            "pid": os.getpid(),
            "rss_mib": round(mem.rss / (1024 * 1024), 2),
            "cpu_user_s": round(cpu.user, 3),
            "cpu_system_s": round(cpu.system, 3),
            "num_threads": int(proc.num_threads()),
            "python_version": sys.version.split()[0],
        }
    except Exception:
        return {"pid": os.getpid(), "python_version": sys.version.split()[0]}


@dataclass(frozen=True)
class AsrHypothesis:
    text: str
    confidence: Optional[float] = None
    avg_logprob: Optional[float] = None
    language: Optional[str] = None


def _confidence_from_logprob(avg_logprob: Optional[float]) -> Optional[float]:
    """exp(avg_logprob) clamped to [0,1].  Heuristic, not calibrated."""
    if avg_logprob is None:
        return None
    try:
        value = math.exp(float(avg_logprob))
    except OverflowError:
        value = 1.0
    return max(0.0, min(1.0, value))


class FasterWhisperBackend:
    """faster-whisper backend for explicit CUDA or CPU execution.

    CUDA requested (device="cuda") requires gpu_budget_mib.  Preflight refuses
    before loading if budget < conservative required MiB or free VRAM is below
    that requirement; a CUDA runtime import/load failure is raised as
    AsrUnavailable and never retried on CPU.  CPU exists only as an explicit
    device="cpu" choice.
    """

    name = "faster-whisper"

    def __init__(
        self,
        model_name: str = "tiny",
        *,
        device: str,
        gpu_budget_mib: Optional[int] = None,
        compute_type: Optional[str] = None,
        download_root: Optional[str] = None,
        cuda_libs_dir: Optional[str] = None,
        language: Optional[str] = None,
        beam_size: int = 5,
        partial_beam_size: int = 1,
        cpu_threads: int = 4,
        local_files_only: bool = False,
        language_detection: bool = True,
    ):
        if device not in ("cuda", "cpu"):
            raise AsrError("invalid_device", "device must be explicitly 'cuda' or 'cpu'", {"device": device})
        self.device = device
        self.model_name = model_name
        self.model_label = f"{model_name}"
        self.language = language
        self.beam_size = int(beam_size)
        self.partial_beam_size = int(partial_beam_size)
        self.cpu_threads = int(cpu_threads)
        self.download_root = download_root
        self.gpu_budget_mib = int(gpu_budget_mib) if gpu_budget_mib is not None else None
        self.compute_type = compute_type or ("float16" if device == "cuda" else "int8")
        self._dll_handle = None
        self._lock = threading.RLock()
        self._partial_ms: list[float] = []
        self._final_ms: list[float] = []
        self._last_partial_ms: Optional[float] = None
        self._last_final_ms: Optional[float] = None
        self._failures = 0
        self.gpu_preflight: dict[str, Any] = {"gpu_checked": False, "reason": "explicit_cpu"}
        self._baseline_vram: Optional[dict[str, int]] = None
        self._vram_after_load: Optional[dict[str, int]] = None
        self._vram_load_delta_mib: Optional[int] = None
        self._vram_peak_delta_mib: Optional[int] = None

        if cuda_libs_dir:
            self._configure_cuda_runtime(cuda_libs_dir)

        if device == "cuda":
            self.gpu_preflight = check_gpu_budget(model_name, self.gpu_budget_mib, device="cuda")
            try:
                import ctranslate2
            except Exception as error:
                raise AsrUnavailable(
                    "cuda_runtime_unavailable",
                    "CUDA requested but ctranslate2 failed to import; no CPU fallback",
                    {"device": "cuda", "error": type(error).__name__ + ": " + str(error)[:200]},
                ) from error
            try:
                count = ctranslate2.get_cuda_device_count()
            except Exception as error:
                raise AsrUnavailable(
                    "cuda_unavailable",
                    "CUDA device count failed; no CPU fallback",
                    {"device": "cuda", "error": type(error).__name__ + ": " + str(error)[:200]},
                ) from error
            if count < 1:
                raise AsrUnavailable("cuda_unavailable", "CUDA requested but no CUDA device is available; no CPU fallback", {"device": "cuda"})
            self._baseline_vram = query_gpu_memory_mib()
            if self._baseline_vram is not None:
                self.gpu_preflight["baseline_used_mib"] = self._baseline_vram["used_mib"]
                self.gpu_preflight["free_before_load_mib"] = self._baseline_vram["free_mib"]

        start = time.perf_counter()
        try:
            from faster_whisper import WhisperModel

            kwargs: dict[str, Any] = {
                "device": device,
                "compute_type": self.compute_type,
                "cpu_threads": self.cpu_threads,
                "local_files_only": bool(local_files_only),
            }
            if self.download_root:
                kwargs["download_root"] = self.download_root
            self._model = WhisperModel(model_name, **kwargs)
        except Exception as error:
            if device == "cuda":
                raise AsrUnavailable(
                    "cuda_runtime_unavailable",
                    "CUDA requested but faster-whisper/CTranslate2 could not load the model; no CPU fallback",
                    {
                        "device": "cuda",
                        "error": type(error).__name__ + ": " + str(error)[:240],
                        "hint": "CUDA 12 cuBLAS/cuDNN DLL directory must be supplied via cuda_libs_dir or HR_AUDIO_CUDA_LIBS_DIR",
                    },
                ) from error
            raise AsrUnavailable(
                "cpu_model_load_failed",
                "explicit CPU model load failed",
                {"device": "cpu", "error": type(error).__name__ + ": " + str(error)[:240]},
            ) from error
        self.load_ms = (time.perf_counter() - start) * 1000.0
        self.loaded_at_monotonic = time.monotonic()

        if device == "cuda":
            self._vram_after_load = query_gpu_memory_mib()
            if self._vram_after_load is not None and self._baseline_vram is not None:
                delta = self._vram_after_load["used_mib"] - self._baseline_vram["used_mib"]
                self._vram_load_delta_mib = max(0, int(delta))
                self._vram_peak_delta_mib = self._vram_load_delta_mib
                if self._vram_load_delta_mib > int(self.gpu_budget_mib or 0):
                    del self._model
                    raise GpuBudgetExceeded(
                        "observed_load_exceeds_budget",
                        "observed VRAM growth after load exceeded declared GPU budget",
                        {
                            "gpu_budget_mib": self.gpu_budget_mib,
                            "observed_delta_mib": self._vram_load_delta_mib,
                            "baseline_used_mib": self._baseline_vram["used_mib"],
                            "after_load_used_mib": self._vram_after_load["used_mib"],
                        },
                    )

    @staticmethod
    def _configure_cuda_runtime(cuda_libs_dir: str) -> None:
        if not os.path.isdir(cuda_libs_dir):
            raise AsrUnavailable("cuda_libs_dir_missing", "cuda_libs_dir does not exist", {"dir_present": False})
        os.environ["PATH"] = cuda_libs_dir + os.pathsep + os.environ.get("PATH", "")
        if os.name == "nt" and hasattr(os, "add_dll_directory"):
            try:
                os.add_dll_directory(cuda_libs_dir)
            except OSError:
                pass

    def start_utterance(self, language: Optional[str] = None) -> "FasterWhisperSession":
        return FasterWhisperSession(self, self.language if language is None else language)

    def _transcribe(self, audio: np.ndarray, *, final: bool, language: Optional[str]) -> AsrHypothesis:
        arr = np.ascontiguousarray(np.asarray(audio, dtype=np.float32))
        if arr.ndim != 1:
            raise ValueError("audio_must_be_mono_1d")
        if len(arr) == 0:
            return AsrHypothesis(text="")
        beam = self.beam_size if final else self.partial_beam_size
        started = time.perf_counter()
        with self._lock:
            try:
                segments, info = self._model.transcribe(
                    arr,
                    language=language,
                    beam_size=beam,
                    temperature=0.0,
                    vad_filter=False,
                    condition_on_previous_text=False,
                    word_timestamps=False,
                )
                filled = list(segments)
            except Exception as error:
                self._failures += 1
                if self.device == "cuda":
                    raise AsrUnavailable(
                        "cuda_inference_failed",
                        "CUDA inference failed; no CPU fallback was attempted",
                        {"error": type(error).__name__ + ": " + str(error)[:240]},
                    ) from error
                raise AsrError(
                    "cpu_inference_failed", None, {"error": type(error).__name__ + ": " + str(error)[:240]}
                ) from error
        elapsed_ms = (time.perf_counter() - started) * 1000.0
        if final:
            self._final_ms.append(elapsed_ms)
            self._last_final_ms = elapsed_ms
            if len(self._final_ms) > 2048:
                del self._final_ms[:-2048]
        else:
            self._partial_ms.append(elapsed_ms)
            self._last_partial_ms = elapsed_ms
            if len(self._partial_ms) > 2048:
                del self._partial_ms[:-2048]
        text = "".join(segment.text for segment in filled).strip()
        logprobs = [segment.avg_logprob for segment in filled if getattr(segment, "avg_logprob", None) is not None]
        avg_logprob = (sum(logprobs) / len(logprobs)) if logprobs else None
        return AsrHypothesis(
            text=text,
            confidence=_confidence_from_logprob(avg_logprob),
            avg_logprob=avg_logprob,
            language=getattr(info, "language", None),
        )

    def _sample_vram(self) -> None:
        if self.device != "cuda" or self._baseline_vram is None:
            return
        current = query_gpu_memory_mib()
        if current is None:
            return
        delta = max(0, current["used_mib"] - self._baseline_vram["used_mib"])
        if self._vram_peak_delta_mib is None or delta > self._vram_peak_delta_mib:
            self._vram_peak_delta_mib = int(delta)

    def stats(self) -> dict[str, Any]:
        """Current structured stats snapshot for co-residency / budget tests."""
        self._sample_vram()
        now = query_gpu_memory_mib() if self.device == "cuda" else None
        if self.device == "cuda":
            if self._baseline_vram is not None and now is not None:
                vram: dict[str, Any] = {
                    "applicable": True,
                    "total_mib": now["total_mib"],
                    "system_used_mib": now["used_mib"],
                    "free_mib": now["free_mib"],
                    "baseline_used_mib": self._baseline_vram["used_mib"],
                    "after_load_used_mib": None if self._vram_after_load is None else self._vram_after_load["used_mib"],
                    "delta_load_mib": self._vram_load_delta_mib,
                    "delta_now_mib": max(0, now["used_mib"] - self._baseline_vram["used_mib"]),
                    "delta_peak_observed_mib": self._vram_peak_delta_mib,
                    "measurement": "whole-GPU nvidia-smi used delta vs before-load baseline; not isolated per-process accounting",
                }
            else:
                vram = {
                    "applicable": True,
                    "error": "nvidia-smi memory query unavailable",
                    "baseline_used_mib": None if self._baseline_vram is None else self._baseline_vram["used_mib"],
                    "delta_load_mib": self._vram_load_delta_mib,
                    "delta_peak_observed_mib": self._vram_peak_delta_mib,
                }
        else:
            vram = {"applicable": False, "reason": "explicit_cpu"}
        return {
            "schema": "hyperreactor.local_audio.worker_stats/1",
            "backend": "faster-whisper",
            "model": self.model_name,
            "device": self.device,
            "compute_type": self.compute_type,
            "device_policy": "explicit_selection_no_fallback",
            "gpu_budget_mib": self.gpu_budget_mib,
            "gpu_required_min_mib": required_gpu_mib_for_model(self.model_name) if self.device == "cuda" else None,
            "gpu_preflight": self.gpu_preflight,
            "vram": vram,
            "load_ms": round(self.load_ms, 3),
            "latency_ms": {
                "partial": _latency_summary(self._partial_ms, self._last_partial_ms),
                "final": _latency_summary(self._final_ms, self._last_final_ms),
            },
            "inference_failures": self._failures,
            "process": _process_stats(),
            "versions": {
                "faster-whisper": _version("faster-whisper"),
                "ctranslate2": _version("ctranslate2"),
                "numpy": _version("numpy"),
            },
            "language": self.language,
            "beam_size_final": self.beam_size,
            "beam_size_partial": self.partial_beam_size,
        }


class FasterWhisperSession:
    """Accumulates one utterance's speech and re-transcribes growing prefixes.

    This is growing-buffer re-decoding (partial hypotheses can revise as more
    audio arrives); it is not faster-whisper internal token streaming.
    """

    def __init__(self, backend: FasterWhisperBackend, language: Optional[str]):
        self.backend = backend
        self.language = language
        self._buffer = np.zeros(0, dtype=np.float32)
        self._last_text: str = ""

    def accept(self, samples: np.ndarray) -> None:
        chunk = np.asarray(samples, dtype=np.float32)
        if chunk.ndim != 1:
            raise ValueError("audio_must_be_mono_1d")
        if len(chunk) == 0:
            return
        self._buffer = np.concatenate((self._buffer, chunk))

    def partial(self) -> Optional[AsrHypothesis]:
        if len(self._buffer) == 0:
            return None
        hyp = self.backend._transcribe(self._buffer, final=False, language=self.language)
        self._last_text = hyp.text
        return hyp

    def finalize(self) -> Optional[AsrHypothesis]:
        if len(self._buffer) == 0:
            return None
        hyp = self.backend._transcribe(self._buffer, final=True, language=self.language)
        if not hyp.text and self._last_text:
            # Final decode was empty although a partial existed; do not lose
            # the only recognized text.  Kept explicit via text only.
            hyp = AsrHypothesis(text=self._last_text, confidence=None, avg_logprob=None)
        return hyp


class SherpaOnlineBackend:
    """sherpa-onnx streaming zipformer transducer (int8), explicit CPU only.

    The PyPI sherpa-onnx 2.0.4 wheel used here exposes CPU execution only;
    requesting CUDA raises gpu_backend_unavailable instead of quietly using
    CPU.  The recognizer keeps per-utterance streaming state and returns
    growing partials after each chunk, with a final result on finalize().
    """

    name = "sherpa-onnx"

    def __init__(
        self,
        model_dir: str,
        *,
        device: str = "cpu",
        num_threads: int = 2,
        model_label: str = "streaming-zipformer-small-bilingual-zh-en-2023-02-16/int8",
        decoding_method: str = "greedy_search",
    ):
        if device != "cpu":
            raise AsrUnavailable(
                "gpu_backend_unavailable",
                "the installed sherpa-onnx 2.0.4 PyPI wheel is CPU-only; choose device='cpu' explicitly or use faster-whisper CUDA",
                {"requested_device": device, "supported_devices": ["cpu"]},
            )
        self.device = "cpu"
        self.compute_type = "int8"
        self.model_label = model_label
        self.model_dir = model_dir
        self.num_threads = int(num_threads)
        self._partial_ms: list[float] = []
        self._final_ms: list[float] = []
        self._last_partial_ms: Optional[float] = None
        self._last_final_ms: Optional[float] = None
        self._failures = 0
        files = {
            "tokens": "tokens.txt",
            "encoder": "encoder-epoch-99-avg-1.int8.onnx",
            "decoder": "decoder-epoch-99-avg-1.int8.onnx",
            "joiner": "joiner-epoch-99-avg-1.int8.onnx",
        }
        paths = {key: os.path.join(model_dir, name) for key, name in files.items()}
        missing = [name for key, name in files.items() if not os.path.isfile(paths[key])]
        if missing:
            raise AsrUnavailable("model_files_missing", "sherpa int8 model files are missing", {"missing": missing})
        start = time.perf_counter()
        try:
            import sherpa_onnx

            self._recognizer = sherpa_onnx.OnlineRecognizer.from_transducer(
                tokens=paths["tokens"],
                encoder=paths["encoder"],
                decoder=paths["decoder"],
                joiner=paths["joiner"],
                num_threads=self.num_threads,
                decoding_method=decoding_method,
                enable_endpoint_detection=False,
                provider="cpu",
            )
        except Exception as error:
            raise AsrUnavailable(
                "model_load_failed",
                "sherpa-onnx recognizer load failed",
                {"error": type(error).__name__ + ": " + str(error)[:240]},
            ) from error
        self.load_ms = (time.perf_counter() - start) * 1000.0
        self.loaded_at_monotonic = time.monotonic()

    def start_utterance(self, language: Optional[str] = None) -> "SherpaSession":
        return SherpaSession(self)

    def _record(self, final: bool, elapsed_ms: float) -> None:
        if final:
            self._final_ms.append(elapsed_ms)
            self._last_final_ms = elapsed_ms
            if len(self._final_ms) > 2048:
                del self._final_ms[:-2048]
        else:
            self._partial_ms.append(elapsed_ms)
            self._last_partial_ms = elapsed_ms
            if len(self._partial_ms) > 2048:
                del self._partial_ms[:-2048]

    def stats(self) -> dict[str, Any]:
        return {
            "schema": "hyperreactor.local_audio.worker_stats/1",
            "backend": "sherpa-onnx",
            "model": self.model_label,
            "device": self.device,
            "compute_type": self.compute_type,
            "device_policy": "explicit_selection_no_fallback",
            "gpu_budget_mib": None,
            "gpu_required_min_mib": None,
            "gpu_preflight": {"gpu_checked": False, "reason": "explicit_cpu"},
            "vram": {"applicable": False, "reason": "explicit_cpu"},
            "load_ms": round(self.load_ms, 3),
            "latency_ms": {
                "partial": _latency_summary(self._partial_ms, self._last_partial_ms),
                "final": _latency_summary(self._final_ms, self._last_final_ms),
            },
            "inference_failures": self._failures,
            "process": _process_stats(),
            "versions": {"sherpa-onnx": _version("sherpa-onnx"), "numpy": _version("numpy")},
            "num_threads": self.num_threads,
        }


class SherpaSession:
    """Incremental sherpa online stream; partials come from internal decoder state."""

    def __init__(self, backend: SherpaOnlineBackend):
        self.backend = backend
        self._stream = backend._recognizer.create_stream()
        self._last_text = ""
        self._final_text: Optional[str] = None

    def _decode_ready(self) -> None:
        rec = self.backend._recognizer
        while rec.is_ready(self._stream):
            rec.decode_stream(self._stream)

    def _result_text(self) -> str:
        # sherpa-onnx 2.0.4 get_result returns str for transducer.
        result = self.backend._recognizer.get_result(self._stream)
        text = result if isinstance(result, str) else getattr(result, "text", str(result))
        return " ".join(text.strip().split())

    def accept(self, samples: np.ndarray) -> None:
        arr = np.ascontiguousarray(np.asarray(samples, dtype=np.float32))
        if arr.ndim != 1:
            raise ValueError("audio_must_be_mono_1d")
        if len(arr) == 0:
            return
        started = time.perf_counter()
        self._stream.accept_waveform(TARGET_RATE, arr)
        self._decode_ready()
        self.backend._record(False, (time.perf_counter() - started) * 1000.0)
        self._last_text = self._result_text()

    def partial(self) -> Optional[AsrHypothesis]:
        if not self._last_text:
            return None
        return AsrHypothesis(text=self._last_text, confidence=None)

    def finalize(self) -> Optional[AsrHypothesis]:
        if self._final_text is not None:
            return AsrHypothesis(text=self._final_text, confidence=None) if self._final_text else None
        started = time.perf_counter()
        # Small tail pad helps the streaming encoder flush trailing frames.
        self._stream.accept_waveform(TARGET_RATE, np.zeros(4800, dtype=np.float32))
        self._stream.input_finished()
        self._decode_ready()
        text = self._result_text()
        self.backend._record(True, (time.perf_counter() - started) * 1000.0)
        self._final_text = text or self._last_text
        return AsrHypothesis(text=self._final_text, confidence=None) if self._final_text else None


def check_gpu_budget(
    model_name: str,
    gpu_budget_mib: Optional[int],
    *,
    device: str = "cuda",
) -> dict[str, Any]:
    """Explicit preflight for GPU workers; raises GpuBudgetExceeded on refusal.

    Called before importing CUDA libraries or loading a model.  CPU is never a
    fallback for a refused GPU request; callers wanting CPU must select it
    explicitly.  Returns evidence fields when accepted.
    """
    if device != "cuda":
        return {"gpu_checked": False, "reason": "explicit_non_cuda_device"}
    required = required_gpu_mib_for_model(model_name)
    if (
        gpu_budget_mib is None
        or isinstance(gpu_budget_mib, bool)
        or not isinstance(gpu_budget_mib, (int, float))
        or int(gpu_budget_mib) <= 0
    ):
        raise GpuBudgetExceeded(
            "gpu_budget_required",
            "device='cuda' requires an explicit positive gpu_budget_mib",
            {"device": "cuda", "model": model_name, "required_min_mib": required, "gpu_budget_mib": gpu_budget_mib},
        )
    budget = int(gpu_budget_mib)
    info: dict[str, Any] = {
        "gpu_checked": True,
        "device": "cuda",
        "model": model_name,
        "required_min_mib": required,
        "gpu_budget_mib": budget,
        "measurement": "conservative pre-load threshold; not a measured footprint for larger models",
    }
    mem = query_gpu_memory_mib()
    if mem is not None:
        info.update(mem)
    if budget < required:
        info.update({"refused": True, "reason": "budget_below_required"})
        raise GpuBudgetExceeded(
            "budget_below_required",
            "declared GPU budget is below the conservative requirement for this model",
            info,
        )
    if mem is None:
        info.update({"refused": True, "reason": "gpu_memory_unavailable"})
        raise GpuBudgetExceeded(
            "gpu_memory_unavailable",
            "nvidia-smi could not read GPU memory, so the GPU budget cannot be checked; no CPU fallback",
            info,
        )
    if mem["free_mib"] < required:
        info.update({"refused": True, "reason": "insufficient_free_vram"})
        raise GpuBudgetExceeded(
            "insufficient_free_vram",
            "free GPU memory is below the conservative requirement for this model",
            info,
        )
    info["refused"] = False
    return info
