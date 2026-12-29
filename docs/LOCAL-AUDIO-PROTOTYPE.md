# Local audio streaming prototype (2026-12-29)

Status: **independent, offline prototype tool** on `dsh/local-audio-stream`.
Not wired into the Host, not a wire format, not part of the default product
path. The full reference (API, schema, mapping table, evidence, limits) is
[tools/local_audio/README.md](../tools/local_audio/README.md); sanitised
machine-readable evidence is in
[tools/local_audio/evidence/](../tools/local_audio/evidence/README.md).

## Why this shape

The Host already defines the voice control plane: checked `VoiceGate`
queries, pending partial merge, explicit `query_final` closure, typed
dedupe/rejections, Redirect cancelling only named voice work, deterministic
Stop. The missing local side is raw audio -> local VAD -> streaming ASR ->
typed partial/final hypotheses -> those gate calls. This prototype supplies
that side in Python 3.14 without changing any Rust production file, wire
format, grant, budget or model route, so it can be reviewed alongside the
independent wire/vision work and later wired by the owners of PR #201/#207.

## Delivered

- `tools/local_audio/local_audio/`: frozen typed `TranscriptEvent` and
  `ControlEvent` with revision, source, backend provenance, audio-span and
  monotonic validity (default partial 1.5 s / final 10 s, half-open, enforced
  at the trusted front end before gate construction and on queue drain).
- `SileroVad` (real ONNX via sherpa-onnx CPU) and test-only `EnergyVad`.
- `FasterWhisperBackend` (explicit CUDA float16 or explicit CPU, mandatory
  positive GPU budget and pre-load refusal; growing-buffer re-decoding
  partials), `SherpaOnlineBackend` (explicit CPU-only int8 streaming
  zipformer decoder state). CUDA is never silently replaced by CPU.
- `LocalAudioWorker`: chunk input -> pipeline -> bounded
  `BoundedTranscriptQueue` (latest-wins partial coalescing, oldest-partial
  eviction, explicit `QueueFullError` when all finals) -> `VoiceBridge`
  (TTL/revision/final guards, strictly increasing seq) -> `VoiceGateMirror`
  -> `VoiceHostMirror` subset with acks. VAD speech onset while a voice round
  or pending utterance is outstanding emits Redirect (default) or Stop.
- `python -m local_audio run-wav | serve-jsonl | probe-microphone | ...`;
  `stats()` exposes VRAM deltas, latency partial/final percentiles, RSS/CPU,
  queue/bridge/host counts for later OCR co-residency runs. `serve-jsonl`
  reuses one resident ASR backend across repeated `transcribe` requests, with
  a fresh VAD/pipeline/queue/bridge/host per request (independent sessions;
  regression test covers two consecutive real CPU transcribes and the same
  fake-backend transport case). Earlier commit `617c1892` reused the flushed
  pipeline and failed the second request with `PipelineClosedError`; fixed in
  the follow-up commit without changing model/device policy or event/gate
  semantics. `run-wav` remains one-shot.
- `kernel/examples/local_audio_voice_probe.rs`: independent JSONL driver of
  the real Rust `VoiceGate`/`VoiceState` used for field-for-field
  conformance; `tools/local_audio/rust_conformance.py` sends 125 synthetic
  commands and reports zero mismatches.

## Verified evidence (details and caveats in README)

- Unit tests: 50 passed (events, gate/state/host mirrors, WAV decode/chunking/
  pacing/energy VAD, partial revisions, TTL, queue bound, barge-in, revocation).
- Real-model tests: 5 passed (GPU tiny en/zh, CPU sherpa, budget refusal,
  explicit device); full suite with Rust probe 56 passed.
- GPU: RTX 4060 Laptop 8 GB, driver 610.62, faster-whisper 1.2.1 /
  CTranslate2 4.9.5, tiny float16, budget 3072 MiB. Synthetic en 3.535 s WAV:
  7 partial revisions + final exact in 884 ms unpaced (wall 3.501 s paced),
  partial p50 53 ms / p95 301 ms, final 70.5 ms, load 1.65 s, VRAM delta load
  177–186 MiB / observed peak 216–236 MiB across committed runs, RSS ~780 MiB.
  zh synthetic two segments got two correct final texts in Traditional script.
  Two-turn synthetic WAV demonstrated Redirect (`Redirected`, supersedes
  [1001], cancelled round [1], new utterance round 2) and Stop (`Stopped`
  reason `voice_stop`, one estop, later speech `Rejected(estopped)`).
- CPU: sherpa streaming zipformer small bilingual zh-en int8 loaded in 0.894 s,
  CPU-only explicitly; single en sentence exact (uppercase), wall 184 ms for
  3.535 s audio, RSS 145 MiB; quality on short second segment/zh probes is
  weaker and reported.
- Budget: `check_gpu_budget("tiny", 64)` / constructor raises
  `GpuBudgetExceeded(budget_below_required, required_min_mib=512)` before load,
  zero CPU fallback; `SherpaOnlineBackend(device="cuda")` raises
  `gpu_backend_unavailable`.
- Real Windows microphone: default laptop microphone stream opened and
  captured 0.5 s (8000 frames, 16 kHz) as **statistics only** (RMS −60.63 dBFS,
  peak 0.01328); nothing saved, returned or used as ASR evidence. Candidate
  WDM-KS loopback device failed with "Blocking API not supported yet".
- Existing Rust `voice_control` suite on this worktree: 25 passed, including
  `voice_final_new_rejected_by_queue_full_or_no_fire_never_marks_closure` and
  `voice_pending_queue_merges_partials_once_and_enforces_bounds_and_dedupe`.
- Models/samples live in an external cache only; repo has SHA-256/size/URL
  manifest and summaries, never binaries, raw real mic audio or accounts.

## Important limits

- Existing Host semantics mean **only still-pending partials merge**. If the
  first partial is admitted immediately it becomes the dispatched request;
  later partials and the final are Duplicate and do not retroactively close or
  edit it. The merge evidence uses simulated voice-lane backpressure and
  admission after final; a production front end that wants merged partials
  must create/queue under capacity or change Host semantics deliberately.
- Python `VoiceHostMirror` is a pinned subset, not the Host: no real model
  round, slots/RPM, transport, archive or device. The Rust probe checks pure
  `VoiceGate`/`VoiceState`; Host authority remains the Rust tests.
- Not yet verified: live microphone speech -> VAD -> ASR accuracy, working
  loopback, full Rust Host integration, joint co-residency with the OCR worker
  (stats/refusal interfaces exist; run once both workers are independently
  reviewed), long-running thermal/CPU behaviour, echo-aware barge-in, adaptive
  endpoint/speaker diarization.
- tiny loses context on short VAD-segmented multi-sentence public speech
  (exploratory JFK run); current positive evidence is synthetic TTS and short
  turns. Confidence from exp(avg_logprob) is uncalibrated; sherpa confidence
  is null. Linear resampling, 60 s/64 MiB WAV cap, 20 s utterance feeding cap
  are prototype bounds.
- Trusted local front end only: events carry no authority; TTL checking is in
  this tool, not a new gate/Host rule; no grants are cached. Open PRs #207/#201
  were inspected only; no push/PR from this branch.

## Reproduce / handoff

See README "Reproduce" for unit, real, CLI, JSONL worker and Rust probe
commands. Environment: Python 3.14.4, Windows 11 x64, external venv with pins
in `tools/local_audio/requirements.txt`; `HR_LOCAL_AUDIO_CACHE` and, for CUDA
CTranslate2, `HR_AUDIO_CUDA_LIBS_DIR` pointing at CUDA 12 cuBLAS/cuDNN DLLs
(we used an existing PyTorch cu126 `torch/lib`; torch is not a project
dependency). Tests are runnable from the repo root; runtime commands from
`tools/local_audio`.
