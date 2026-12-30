"""HyperReactor local-audio streaming prototype (independent Python tool).

This package is an isolated local front-end prototype.  It does not change
HyperReactor's Rust host, wire protocol, model routes or grants.  See
tools/local_audio/README.md for verified scope and limitations.
"""

from .audio import MicrophoneError, WavAudio, microphone_chunks, paced_chunks, probe_microphone, read_wav_pcm16
from .asr import (
    AsrError,
    AsrHypothesis,
    AsrUnavailable,
    FasterWhisperBackend,
    GpuBudgetExceeded,
    SherpaOnlineBackend,
    check_gpu_budget,
    query_gpu_memory_mib,
)
from .bridge import BridgeResult, VoiceBridge
from .events import BackendInfo, ControlEvent, SourceInfo, TranscriptEvent
from .loopback import LoopbackError, loopback_chunks, probe_loopback
from .gate import (
    VoiceAck,
    VoiceGateError,
    VoiceGateMirror,
    VoiceHostMirror,
    VoiceIndication,
    VoiceStateMirror,
)
from .pipeline import BoundedTranscriptQueue, LocalAudioPipeline, PipelineClosedError, QueueFullError
from .vad import EnergyVad, SileroVad
from .worker import LocalAudioWorker

__all__ = [
    "AsrError",
    "AsrHypothesis",
    "AsrUnavailable",
    "BackendInfo",
    "BoundedTranscriptQueue",
    "BridgeResult",
    "ControlEvent",
    "EnergyVad",
    "FasterWhisperBackend",
    "GpuBudgetExceeded",
    "LocalAudioPipeline",
    "LocalAudioWorker",
    "LoopbackError",
    "MicrophoneError",
    "PipelineClosedError",
    "QueueFullError",
    "SherpaOnlineBackend",
    "SileroVad",
    "SourceInfo",
    "TranscriptEvent",
    "VoiceAck",
    "VoiceBridge",
    "VoiceGateError",
    "VoiceGateMirror",
    "VoiceHostMirror",
    "VoiceIndication",
    "VoiceStateMirror",
    "WavAudio",
    "check_gpu_budget",
    "loopback_chunks",
    "microphone_chunks",
    "probe_loopback",
    "paced_chunks",
    "probe_microphone",
    "query_gpu_memory_mib",
    "read_wav_pcm16",
]