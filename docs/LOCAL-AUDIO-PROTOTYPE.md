# Local audio streaming prototype (2026-12-29; review/polish + WASAPI loopback 2026-12-30)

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
  monotonic validity (default partial 1.5 s / final 10 s, half-open). Checked
  at the trusted front end before gate construction, on queue drain, and — a
  prototype-local extension stricter than current Rust Host — rechecked by the
  Python Host mirror before pending admission/dispatch. Expired pending items
  are typed dropped (`stale_event`), never dispatched and cannot block later
  valid items; the admission guard is not Rust Host behavior/equivalent.
- `SileroVad` (real ONNX via sherpa-onnx CPU) and test-only `EnergyVad`.
- `FasterWhisperBackend` (explicit CUDA float16 or explicit CPU, mandatory
  positive GPU budget and pre-load refusal; growing-buffer re-decoding
  partials), `SherpaOnlineBackend` (explicit CPU-only int8 streaming
  zipformer decoder state). CUDA is never silently replaced by CPU.
- `LocalAudioWorker`: chunk input -> pipeline -> bounded
  `BoundedTranscriptQueue` (latest-wins partial coalescing, oldest-partial
  eviction, explicit `QueueFullError` when all finals; `stats()` reports the
  actual `max_len_observed` high-water mark, not capacity) -> `VoiceBridge`
  (TTL/revision/final guards, strictly increasing seq) -> `VoiceGateMirror`
  -> `VoiceHostMirror` subset with acks. VAD speech onset while a voice round
  or pending utterance is outstanding emits Redirect (default) or Stop.
- `python -m local_audio run-wav | run-microphone | serve-jsonl | probe-microphone | ...`;
  `stats()` exposes VRAM deltas, latency partial/final percentiles, RSS/CPU,
  queue/bridge/host counts for later OCR co-residency runs. `serve-jsonl`
  reuses one resident ASR backend across repeated `transcribe` requests, with
  a fresh VAD/pipeline/queue/bridge/host per request (independent sessions;
  regression test covers two consecutive real CPU transcribes and the same
  fake-backend transport case). Earlier commit `617c1892` reused the flushed
  pipeline and failed the second request with `PipelineClosedError`; fixed in
  the follow-up commit without changing model/device policy or event/gate
  semantics. `run-wav` remains one-shot.
- `python -m local_audio run-microphone` (timed, default 5 s, max 60 s) now
  wires the existing `audio.microphone_chunks` real `sounddevice.InputStream`
  into the same `LocalAudioWorker`: per-chunk `submit_chunk`, `finish`, shared
  summary/ack/stats/JSONL writers with `run-wav`. Options include
  `--input-device`, `--seconds`, `--chunk-ms` and all explicit backend/admission/
  gate options; `--device` stays the compute device (`cuda|cpu`), input index is
  `--input-device`. Source is honestly `kind="microphone_chunks"`,
  `raw_audio_saved=false`, no sha256/bytes; raw samples are never printed,
  logged or saved, and no WAV/synthetic fallback exists. Invalid args or device
  open/read/empty failures raise typed `MicrophoneError`, printed as JSON error
  with exit code 5 and no summary output files.
- Optional Windows WASAPI loopback: `run-microphone --input-source loopback
  [--play-wav <synthetic/public WAV>]` lazily uses `soundcard==0.4.6` (pinned in
  `requirements-optional.txt`, not core requirements) to capture the default
  speaker loopback as float PCM, mean-downmix mono, and feed the same worker;
  `--play-wav` lazily uses winsound async playback after recorder open and
  purges in finally. `probe-loopback` reports stats only. Source is honestly
  `wasapi_loopback` / `loopback:default-speaker`, `raw_audio_saved=false`, no
  hashes/bytes/samples. Typed `LoopbackError` (`error_kind="loopback_error"`,
  exit 5) covers missing soundcard, unavailable/non-loopback device, open/read/
  empty/playback failures and invalid args; never falls back to microphone/WAV/
  synthetic input. Default tests inject fake soundcard/winsound and need neither
  the dependency nor real hardware/audio.
- `kernel/examples/local_audio_voice_probe.rs`: independent JSONL driver of
  the real Rust `VoiceGate`/`VoiceState` used for field-for-field
  conformance; `tools/local_audio/rust_conformance.py` sends 125 synthetic
  commands and reports zero mismatches.

## Verified evidence (details and caveats in README)

- Unit tests: 78 passed (events, gate/state/host mirrors, WAV decode/chunking/
  pacing/energy VAD, partial revisions, TTL before gate + at pending admission,
  queue bound/actual peak, barge-in, revocation, serve-jsonl reuse, control
  TTL expiry/boundary/replay, worker final TTL before admission, fake-device
  probe/run-microphone full-chain paths and typed failures, plus fake soundcard/
  winsound loopback adapter/probe/CLI and typed LoopbackError paths).
- Real-model tests: 8 passed (GPU tiny en/zh, CPU sherpa, budget refusal,
  explicit device, real CPU and real GPU serve-jsonl two-request reuse, and
  real CPU sherpa + Silero `run-microphone` fed by fake sounddevice synthetic
  TTS PCM); full suite including the Rust probe: 87 passed (78 unit + 8 real +
  1 probe). Optional real tests skip when the external cache/CUDA libs/probe
  env are absent; default pytest never opens a real microphone/speaker.
- GPU: RTX 4060 Laptop 8 GB, driver 610.62, faster-whisper 1.2.1 /
  CTranslate2 4.9.5, tiny float16, budget 3072 MiB. Regenerated post-review
  evidence: synthetic en 3.535 s WAV got 7 partial revisions + final exact in
  652 ms unpaced (paced wall 3.501 s), partial p50 29 ms / p95 282 ms, final
  58 ms, load 4.33 s; VRAM delta load 178–186 MiB / observed peak 228–236 MiB
  across committed runs (baseline 1071–1078 MiB), RSS 773–776 MiB. zh synthetic
  two segments got two correct final texts in Traditional script.
  Two-turn synthetic WAV demonstrated Redirect (`Redirected`, supersedes
  [1001], cancelled round [1], new utterance round 2) and Stop (`Stopped`
  reason `voice_stop`, one estop, later speech `Rejected(estopped)`).
- CPU: sherpa streaming zipformer small bilingual zh-en int8 loaded in 0.752 s,
  CPU-only explicitly; single en sentence exact (uppercase), wall 172 ms for
  3.535 s audio, RSS 145.7 MiB; quality on short second segment/zh probes is
  weaker and reported.
- Real-backend microphone path: optional cache test injects the synthetic SAPI
  TTS float PCM through a fake `sounddevice` module into `run-microphone` with
  real Silero VAD + real sherpa CPU + gate -> final sentence exact, 56,560
  frames / 36 chunks, source kind `microphone_chunks`, raw_audio_saved=false,
  only events.jsonl/stats.json/summary.json written. This is a fake-device test,
  not a physical microphone recording.
- Real WASAPI loopback (manual hardware evidence, 2026-12-30): `probe-loopback
  --seconds 4.5 --play-wav <synthetic SAPI TTS WAV>` opened the default speaker
  loopback (soundcard 0.4.6) and captured 4.5 s / 72,000 frames / 45 chunks
  (RMS −12.44 dBFS, peak 0.99255, raw_audio_saved=false). `run-microphone
  --input-source loopback --play-wav ...` with real Silero VAD + real sherpa
  CPU produced 8 partials and exact final `PLEASE OPEN THE SETTINGS AND CHECK
  THE NETWORK STATUS`, Queued→Updated×7→Finalized, wall 4615.9 ms (includes
  4.5 s capture), RSS 154.4 MiB; post-run admission started round 1 with that
  final. Evidence: `evidence/loopback-wasapi-sapi-en-sherpa.json` and
  `evidence/loopback-wasapi-probe.json` (sanitized, no names/paths/raw).
- Budget: `check_gpu_budget("tiny", 64)` / constructor raises
  `GpuBudgetExceeded(budget_below_required, required_min_mib=512)` before load,
  zero CPU fallback; `SherpaOnlineBackend(device="cuda")` raises
  `gpu_backend_unavailable`.
- Real Windows microphone: default laptop microphone stream opened once during
  manual evidence capture and captured 0.5 s (8000 frames, 16 kHz) as
  **statistics only** (RMS −60.63 dBFS, peak 0.01328); nothing saved, returned
  or used as ASR evidence. Candidate WDM-KS loopback device failed with
  "Blocking API not supported yet". Default pytest injects a fake sounddevice
  module (`test_microphone.py`, 10 tests: 5 probe + 5 run-microphone) and never
  touches real hardware; `probe_microphone` reports `raw_audio_saved: false` on
  success and failure paths, returning JSON stats only with no frames/samples
  on any error. `run-microphone` typed exit-5 failures (query/open/read/empty,
  invalid seconds/chunk/rate) write no output files and never call WAV fallback.
- Existing Rust `voice_control` suite on merged worktree `de82c09c`: **27
  passed; 0 failed** (1.68 s), including
  `voice_final_new_rejected_by_queue_full_or_no_fire_never_marks_closure` and
  `voice_pending_queue_merges_partials_once_and_enforces_bounds_and_dedupe`.
  The pre-merge repair commit `1bd88797` had 25 passed (1.47 s); merging main
  added two queued-recipient tests to `kernel/tests/voice_control.rs`.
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
- Physical microphone -> VAD -> ASR acoustic accuracy remains unverified: that
  path is wired through `run-microphone`/`microphone_chunks` but has not been run
  with physical speech in this pass. WASAPI loopback IS verified on this
  machine/default speaker route with synthetic TTS (soundcard 0.4.6); other
  machines/drivers, non-default endpoints, muted/exclusive/DRM audio and
  faster-whisper-GPU loopback remain unverified. WASAPI loopback captures every
  application sound on the default output, so use it only in quiet/owned
  synthetic/public-audio contexts and never commit real loopback transcripts.
  Still unverified: live mic speech/noise, full Rust Host integration, joint co-residency with the OCR
  worker (stats/refusal interfaces exist), long-running thermal/CPU behaviour,
  echo-aware barge-in, adaptive endpoint/speaker diarization.
- tiny loses context on short VAD-segmented multi-sentence public speech
  (exploratory JFK run); current positive evidence is synthetic TTS and short
  turns. Confidence from exp(avg_logprob) is uncalibrated; sherpa confidence
  is null. Linear resampling, 60 s/64 MiB WAV cap, 20 s utterance feeding cap
  are prototype bounds.
- Trusted local front end only: events carry no authority; TTL checking lives
  in this Python tool and prototype Host mirror, not in Rust `VoiceGate`/
  `Host`. Current Rust pending items have no `valid_until` and are not
  rechecked at admission; the Python mirror adds that guard locally (documented
  and tested), so equivalence with Rust is explicitly not claimed. No grants
  are cached. Open PRs #207/#201 were inspected only; no push/PR from this
  branch.
- Transcript text is not written to disk by the worker, but process memory
  retains it: bridge history is bounded (2048), known/finalized history is
  bounded by the state mirror, while `HostMirror.dispatched`, `rounds` and
  `barge_in_events` grow without a cap during one long-lived worker session.
  `serve-jsonl` creates a fresh worker per request, bounding cross-request
  retention. A product service should cap these before untrusted content.
- Summary `provenance` is a caller assertion via `--provenance` (default:
  unverified); the six evidence runs pass an explicit synthetic-TTS label and
  their WAV hashes match the committed manifest. Summaries also contain the
  host-local `process.pid`, not a path or account. Upstream licenses are
  recorded in the manifest and README with provenance caveats.

## Reproduce / handoff

See README "Reproduce" for the per-file test matrix (78 unit + 8 optional real
+ 1 optional Rust probe = 87) and the `run-microphone`/loopback documentation,
commands and the three runtime/test variables
`HR_LOCAL_AUDIO_CACHE`, `HR_AUDIO_CUDA_LIBS_DIR` (CUDA 12 cuBLAS/cuDNN DLLs for
CTranslate2; we used an existing PyTorch cu126 `torch/lib`, torch is not a
project dependency) and `HR_AUDIO_GATE_PROBE` (built Rust JSONL probe
executable). Environment: Python 3.14.4, Windows 11 x64, external venv with
pins in `tools/local_audio/requirements.txt` (including `av==19.1.0`). Tests
are runnable from the repo root; runtime commands from `tools/local_audio`.