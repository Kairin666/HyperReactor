# Local audio streaming prototype (VAD + streaming ASR + VoiceGate bridge)

Independent Python 3.14 tool on branch `dsh/local-audio-stream` (base `3ec81e0d`).
It turns real chunked audio into typed partial/final transcript events and maps
them onto the existing `VoiceGate` semantics. **It is a local front-end
prototype, not a HyperReactor wire feature and not authority**: it adds no
grants, does not call a model API, does not write transcripts to disk (it still
holds transcript text in process memory, see known gaps) and does not change
Rust host defaults, wire formats or model routes. No push or pull request is
made from this branch.

Open PRs checked before editing: #207 (pending voice binding to receiving
Trigger) and #201 (`ProgramCtx::stage_audio` / `voice_indication`). This work
does not modify their files; only new Python files under `tools/local_audio/`,
one new example `kernel/examples/local_audio_voice_probe.rs` and one new public
document are added.

## What is real and what is not

| Piece | State in this prototype |
| --- | --- |
| Real WAV input | `run-wav` decodes 16 kHz PCM16 WAV and feeds real chunks (paced replay optional). Evidence uses synthetic local SAPI TTS and hash-manifested samples; no audio binary is committed. |
| Real Windows microphone | `probe-microphone` opened the default laptop microphone array once during manual evidence capture and reported 0.5 s (8000 frames) of RMS/peak statistics only; **no raw microphone audio was written, returned or used as ASR evidence**. See [evidence/microphone-probe.json](evidence/microphone-probe.json). `run-microphone` now wires the existing `audio.microphone_chunks` real-sounddevice iterator into the timed worker path (blocking InputStream, `--seconds`, `--chunk-ms`, `--input-device`); its 10 unit tests inject a fake `sounddevice` module and never open real hardware. `raw_audio_saved: false` is explicit on probe and microphone-run success/failure paths; `run-microphone` outputs only transcript/event/ack/stats JSON, never raw samples or files. Real microphone -> VAD -> ASR acoustic accuracy is **still not verified** (this pass used fake sounddevice PCM with real sherpa CPU only in the optional cache test). |
| Loopback | **Verified via optional `soundcard` 0.4.6 WASAPI loopback on this Windows machine**: synthetic SAPI TTS WAV played by winsound to the default speaker was captured as float PCM and routed through the timed worker -> real Silero VAD -> real sherpa CPU -> gate, producing the exact final sentence. No samples saved; evidence [loopback-wasapi-sapi-en-sherpa.json](evidence/loopback-wasapi-sapi-en-sherpa.json) + [loopback-wasapi-probe.json](evidence/loopback-wasapi-probe.json). `soundcard` is lazy/optional (`requirements-optional.txt`); default tests use fake soundcard/winsound and never touch real audio. Earlier WDM-KS sounddevice candidate failed (`Blocking API not supported yet`) and remains recorded in `microphone-probe.json`. Hardware/driver route is machine-specific; physical-microphone speech accuracy remains unverified. |
| Local VAD | **Real Silero VAD ONNX** through sherpa-onnx `VoiceActivityDetector`, CPU, 512-sample frames (masked public release model, no weights in repo). Deterministic RMS `EnergyVad` is test-only and labelled `energy_rms`, never presented as a learned VAD. |
| Streaming ASR (GPU) | **Real faster-whisper 1.2.1 + CTranslate2 4.9.5**, `Systran/faster-whisper-tiny` float16 on RTX 4060 Laptop 8 GB, explicit `--device cuda --gpu-budget-mib 3072`. Growing-buffer re-decoding gives revised partials; not internal token streaming. |
| Streaming ASR (CPU) | **Real sherpa-onnx 2.0.4** streaming zipformer small bilingual zh-en int8, explicitly `--device cpu`; true per-utterance incremental decoder state. sherpa's PyPI wheel is CPU-only here and `device=cuda` is refused, never switched to CPU silently. |
| VoiceGate mapping | Pure checked construction and pending/final/dedupe state are compared field-by-field with compiled Rust `VoiceGate`/`VoiceState` (125 commands, 0 mismatches). Host ack/admission effects are exercised through a small Python host mirror pinned to documented Rust semantics; the existing Rust `voice_control` suite passes unchanged on this merged worktree: **27 tests on HEAD `de82c09c`** (25 on pre-merge repair commit `1bd88797`; merging main added the two queued-recipient tests in `kernel/tests/voice_control.rs`). **No full Rust Host + live ASR integration was performed.** |
| OCR co-residency | Not yet run. The worker exposes `stats()` and the JSONL `serve-jsonl` protocol for a later joint VRAM/CPU/RSS run; GPU budget refusal is explicit. |

## Layout

```
tools/local_audio/
  local_audio/
    events.py      typed transcript/control events, TTL validity, JSON schema
    audio.py       PCM16 WAV reader, resample, sample-exact chunking, pacing, mic probe/chunks
    vad.py         SileroVad (sherpa-onnx CPU) and deterministic EnergyVad (tests)
    asr.py         FasterWhisperBackend (explicit CUDA/CPU + budget) and SherpaOnlineBackend (explicit CPU)
    gate.py        VoiceGateMirror, VoiceStateMirror, VoiceHostMirror
    bridge.py      typed events -> gate indications -> host ack; TTL + revision guards
    pipeline.py    LocalAudioPipeline (frames -> VAD -> ASR -> events) + BoundedTranscriptQueue
    worker.py      LocalAudioWorker: pipeline + queue + bridge, barge-in at speech onset, stats()
    cli.py         python -m local_audio run-wav | run-microphone | serve-jsonl | probe-*
  rust_conformance.py        Python-vs-Rust VoiceGate/VoiceState comparison runner
  tests/                      pytest suites (unit; optional real-model and Rust probe)
  evidence/                   sanitised, path-free run summaries + manifest + probe stats
  requirements.txt
```

Additional Rust probe: `kernel/examples/local_audio_voice_probe.rs` (new file;
only public `hyperreactor_kernel::voice::{VoiceGate, VoiceState}`; no Host
transport or production behaviour changed).

## Transcript and barge-in events

`TranscriptEvent` (schema `hyperreactor.local_audio.transcript/1`) fields:

- `event`: `transcript.partial` | `transcript.final`, `kind`, `is_final`
- `utterance_id` (> 0), `revision` (starts at 1, strictly increases per utterance; final gets its own next revision)
- `text` (non-empty after generation), `confidence` in [0,1] or null
  (`exp(-mean avg_logprob)`, heuristic and **not calibrated**; null for sherpa)
- `audio_start_us`, `audio_end_us`: source/VAD-stream relative speech span in integer microseconds
- `created_at_us`, `valid_from_us` (same), `valid_until_us`, `ttl_us`:
  local monotonic microseconds; validity is the half-open window
  `[created_at_us, valid_until_us)`. Defaults: partial 1.5 s, final 10 s.
- `source`: `{kind, id, sample_rate_hz, channels, clock, paced}`; `kind` is
  `wav_file_chunks`, `microphone` or `synthetic`; `id` is a caller label (file
  basename), never an absolute path.
- `backend`: `{asr, model, device, compute_type, vad, vad_model}` provenance.

`ControlEvent` (schema `hyperreactor.local_audio.control/1`) is either
`barge_in_redirect` with `supersedes` or `barge_in_stop` with `reason`; it
carries `source` and the same validity window and never carries transcript
text for the model. Events are frozen dataclasses; JSON round-trip is tested.

**Validity is enforced by this trusted front end before constructing a gate
indication**: `VoiceBridge.handle` returns `status="expired"`,
`reason="stale_event"` without consuming a seq or touching host state, and
`BoundedTranscriptQueue.drain(now)` drops expired entries.

**Admission-time TTL recheck — prototype-local, stricter than the current Rust
Host.** The bridge passes each accepted event's half-open `valid_until_us` to
the Python `VoiceHostMirror`, which stores it on `PendingVoice.valid_until_us`
(pure `VoiceStateMirror.submit_query[_final](..., valid_until_us=...)`). Before
`_service_front` admits/dispatches a pending item it checks
`now >= valid_until_us` again. An expired item is removed without dispatch,
emits `voice.rejected {reason:"stale_event", kind:"expired"}`,
increments `host.expired_pending`, and `try_admit_front(now)` returns
`("expired", "stale_event")`; `try_admit_all(now)` continues to later valid
pending items. A new-query entry sweeps expired pending slots before the
`max_pending` check; an accepted partial/final update for an existing pending
id refreshes its `valid_until_us` before sweeping. `voice_indication(...,
valid_until_us=...)` directly rejects `now >= valid_until_us` with
`Rejected(stale_event)` and no state mutation; worker speech onset expires
pending items before barge-in outstanding-work detection. Tests cover the
reviewer counterexample (queued final created 1.0 s / valid 1.1 s, admission at
5.0 s -> typed expiry, zero dispatch), the half-open boundary
(`valid_until - 1` starts, `valid_until` expires), final-update TTL refresh,
`try_admit_all` skipping an expired head, and a fresh query reclaiming an
expired queue slot. Calls without `valid_until_us` (plain gate/Rust probe
conformance) keep the original no-TTL behavior.

This guard is **only in the Python prototype mirror**. Current Rust
`VoiceState`/`PendingVoice` and the Host have **no** `valid_until` field and do
**not** recheck pending TTL at admission; the 125-command Rust probe compares
only the pure gate/state without this extension. A product integration must add
an equivalent guard in Rust (the bridge-only check is insufficient once text is
queued). The docs and tests do not claim Rust Host TTL equivalence.

**ControlEvent TTL** uses the same half-open window and is checked before any
gate seq allocation or host call. Expired Redirect/Stop (including exactly
`now == valid_until_us`) returns `expired/stale_event` with no indication, ack,
seq consumption, host event, round cancellation or estop. At
`valid_until_us - 1` a Stop executes once (`Stopped`, one estop, one
`voice.stopped`); replaying the same still-valid event returns `AlreadyStopped`
with no second estop, and replaying it at `valid_until_us` is expired/no seq.
Pinned by `test_expired_control_ttl_is_half_open_and_never_executes_redirect_or_stop`
and `test_valid_control_at_boundary_runs_once_and_replay_never_repeats_effects`;
a worker audio -> final -> post-run admission TTL counterexample is pinned by
`test_worker_final_event_expires_before_post_run_admission_and_never_dispatches`.

## VoiceGate mapping (pinned by tests)

| Local event | Existing gate call | Mirrored Host outcome (Python mirror, not live Host) |
| --- | --- | --- |
| `partial` transcript | `VoiceGate.query(seq, utterance_id, text, confidence, at_us)` with `is_final=false` | New pending utterance: `Queued` (reason `voice_slots` while simulated lane full) or `Accepted` (starts round if lane free); revision of still-pending id: `Updated` merges text/confidence/seq and emits no second trigger; revision after dispatch: `Duplicate` no-op. |
| `final` transcript | `VoiceGate.query_final(...)` | Pending id: `Finalized` closes it; final replaces pending text/confidence/seq/at_us before use. New id: `Accepted`/`Queued` records closure only after that outcome; late revisions become `Rejected(utterance_finalized)`. Final on an already dispatched/redirected known id is `Duplicate` and never retroactively closes it. |
| `barge_in_redirect` at new speech onset | `VoiceGate.redirect(seq, control_id, supersedes, at_us)` (control id = new utterance id; new speech then uses fresh queries) | `Redirected`; supersedes named pending ids first and cancels named live voice rounds; unknown/duplicate ids `ignored`; only voice rounds are cancelled; old ids' later events are no-ops. |
| `barge_in_stop` at new speech onset | `VoiceGate.stop(seq, control_id, reason, at_us)` | `Stopped` reason `voice_stop`; clears pending and live voice rounds, emits one `estop{reason:"voice_stop",source:"voice"}`; later speech is `Rejected(estopped)`; repeated Stop is `AlreadyStopped`. Local/deterministic; no model permission required. |

Important existing-semantics limits that the prototype **does not hide**:

1. **Only pending partials merge.** When the first partial is admitted
   immediately (free voice lane), it becomes the actual round's payload;
   subsequent partials and the final are `Duplicate` and the dispatched text
   stays the first partial. This is visible in the barge-in evidence
   (`dispatched` text is `"Please open"` / `"Please turn."`). A merged partial
   update path requires the speech to arrive while the lane is full or queued;
   the merge evidence simulates that backpressure then admits once at the end.
   The prototype does not add transcript replacement for active rounds.
2. Gate checks in `VoiceGateMirror` use the Rust codes (`invalid_sequence`,
   `invalid_utterance`, `missing_transcript`, `empty_transcript`,
   `transcript_too_large`, `invalid_confidence`, `empty_supersedes`,
   `too_many_supersedes`, `stop_reason_too_long`). The host mirror adds
   `voice_disabled`, `sequence_replay`, `queue_full`, `utterance_finalized`,
   `estopped`, `no_fire`, `no_inference`, `no_commit`, plus `Redirected`/
   `Stopped` handling. Unknown or malformed indications never reach production
   Rust through this tool.
3. The Python host mirror is **not** the Host and proves no Host admission or
   model receipt beyond these pinned rules. The Rust probe covers `VoiceGate` and
   `VoiceState` field-for-field; existing `kernel/tests/voice_control.rs`
   remains the Host authority.

### Permission withdrawal (verified assertions)

- `test_host_new_final_rejected_no_fire_records_no_closure_no_dispatch`:
  revoke `FIRE` → new final gets `Rejected(no_fire)`, no closure event, no
  dispatch, no pending; the id is known-but-not-finalized (retry is Duplicate).
- `test_permission_withdrawal_while_pending_rejects_pending_without_dispatch`:
  partial pending while lane full → revoke `FIRE` → capacity returns and host
  admission attempt returns `rejected/no_fire`; pending cleared, zero
  dispatch; later speech for that known id is Duplicate/no-op.
- `test_permission_withdrawal_after_pending_audio_partial_blocks_admission_and_later_audio`:
  the same path with real amplitude audio through `EnergyVad` pipeline events:
  first partial `Queued`, revoke, admission `no_fire`, later partials/final
  all `Duplicate`, zero dispatch, no finalized event.
- `test_host_missing_inference_or_commit_right_is_rejected`: missing
  `INFERENCE`/`COMMIT` → `Rejected(no_inference)`/`Rejected(no_commit)`,
  zero dispatch. Rights are read live at admission; the bridge holds no grant.
- Upstream Rust evidence on this merged worktree (`de82c09c`): `cargo test --quiet
  --locked --offline --manifest-path kernel/Cargo.toml --test voice_control --
  --test-threads=1` → **27 passed; 0 failed** (1.68 s), including
  `voice_final_new_rejected_by_queue_full_or_no_fire_never_marks_closure`,
  `voice_pending_queue_merges_partials_once_and_enforces_bounds_and_dedupe`, and
  the two queued-recipient tests added by merging main. The pre-merge repair
  commit `1bd88797` had 25 tests (1.47 s); the earlier docs count of 25 was
  accurate for that commit but stale after the main merge.

## Queue backlog bound and expiry

`BoundedTranscriptQueue(max_events)` enforces `len(queue) <= max_events` on
every offer:

- newer partial for the same utterance **coalesces/replaces** the queued partial;
- when full, an incoming partial evicts the **oldest queued partial**; if the
  queue is all finals it raises `QueueFullError("queue_full")`;
- a final evicts the oldest queued partial if full; **finals are never silently
  dropped**: if full of finals the offer raises `QueueFullError` explicitly;
- `drain(now_us)` removes expired entries (half-open TTL) and returns the rest
  FIFO. Counters: offered/queued/coalesced/dropped/evicted/refused/expired/drained.

`stats()` reports `max_events` (capacity), `current_len`, and
`max_len_observed` = the actual high-water mark of `len(queue)` updated on
every offer (0 if nothing was ever queued; never just the capacity). With the
default worker `auto_drain=True`, each event is drained right after it is
offered, so regenerated evidence shows `max_len_observed: 1`, not 64
(previously the field wrongly returned capacity; fixed after review).
`test_queue_stats_report_actual_observed_peak_not_capacity` pins peak 0->2->2
across coalesce/drain and refusal behavior; the paused-consumer test pins the
bound under backpressure. `latency_ms.*.count` counts backend decode calls
(including chunk-level sherpa calls and finalize calls), not emitted partial
events; compare with `pipeline.partial_events`/`event_counts` for event counts.

Tests pin: max 3 queue with 5 utterance partials ends at 3 entries and 2
evictions; coalescing leaves newest revision; finals evict partials and then
refuse a fourth final; a paused-consumer worker with `max_queue=2` processes
real energy VAD audio with queue length always ≤ 2 and passes only the newest
partial + final; VoiceState/Host mirror `max_pending=1` returns
`Rejected(queue_full)` for a second pending utterance and a new final rejected
by queue_full is not finalized.

## Device and GPU budget policy (no silent CPU fallback)

- `device` is mandatory and explicit: `"cuda"` or `"cpu"`.
  `FasterWhisperBackend(device="cuda")` requires a positive integer
  `gpu_budget_mib`.
- Preflight `check_gpu_budget` computes a conservative model requirement
  (tiny/tiny.en 512 MiB; base 1024; small 2048; larger 3072; unknown 2048 —
  only tiny was measured) and refuses with typed `GpuBudgetExceeded` codes
  `gpu_budget_required`, `budget_below_required`, `gpu_memory_unavailable`,
  `insufficient_free_vram` **before importing CUDA libraries/loading a model**.
  Example: `check_gpu_budget("tiny", 64)` →
  `GpuBudgetExceeded(code="budget_below_required", details={required_min_mib:512, gpu_budget_mib:64,...})`.
- After load, observed whole-GPU delta is compared to the budget; over-budget
  raises `observed_load_exceeds_budget` and drops the model, no CPU retry.
- Any CUDA request/load/inference failure raises a typed `AsrUnavailable`;
  there is no `except: device="cpu"` fallback anywhere. The typed codes:
  `cuda_unavailable` (device-count call failed or reported no CUDA device),
  `cuda_runtime_unavailable` (CTranslate2 import, faster-whisper/CTranslate2
  model load, or CUDA library initialization failed before the model was
  ready), `cuda_inference_failed` (the first/later `transcribe()` call raised;
  observed on the real missing-library path), and `cuda_libs_dir_missing`
  (explicit directory does not exist). CPU `faster-whisper` is a separate
  explicit `device="cpu"` construction. `SherpaOnlineBackend(device="cuda")`
  raises `AsrUnavailable("gpu_backend_unavailable")` because the installed
  wheel is CPU-only. None of these paths retries on CPU or reuses a partial
  result.
- CTranslate2 on Windows needed CUDA 12 `cublas64_12.dll`/`cudnn64_9.dll`:
  we pass the existing PyTorch `.../torch/lib` directory via
  `--cuda-libs-dir` (or `HR_AUDIO_CUDA_LIBS_DIR`), which prepends PATH and
  adds a DLL directory before importing CTranslate2. Without it, the real
  reviewer run (and our code path) loaded the model but the first inference
  raised `AsrUnavailable(code="cuda_inference_failed",
  details.error="RuntimeError: Library cublas64_12.dll is not found or cannot
  be loaded")`; earlier failures can surface as `cuda_runtime_unavailable` or
  `cuda_unavailable` depending on the phase. No CPU fallback in any case. Torch
  itself was not installed into the cache venv.
- faster-whisper 1.2.1 with PyAV 19.1.0 raises `TypeError: open() got an
  unexpected keyword argument 'metadata_errors'` when given a WAV path. We
  always decode WAV ourselves and pass a float32 mono numpy array to
  `transcribe()`, avoiding that path. `requirements.txt` pins `av==19.1.0` to
  reproduce the tested environment rather than resolving an arbitrary newer
  PyAV.

## External cache and models (never committed)

Set `HR_LOCAL_AUDIO_CACHE` to a directory outside the repository (and
`HR_AUDIO_CUDA_LIBS_DIR` for CUDA runtime DLLs). Runtime caches created here:
an external Python 3.14.4 venv + `models/` + `audio/`; the repo only stores
[sanitised manifests and summaries](evidence/README.md).

| Item | Source | Bytes / hash (SHA-256 prefix) |
| --- | --- | --- |
| Silero VAD ONNX | https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/silero_vad.onnx | 643,854 B, `9e2449e1…` |
| sherpa streaming zipformer small zh-en 2023-02-16 archive | https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-streaming-zipformer-small-bilingual-zh-en-2023-02-16.tar.bz2 | 458,187,351 B, `2b7c6332…` |
| … extracted int8 files used (encoder/decoder/joiner/tokens) | same archive | 49,752,335 B total |
| `Systran/faster-whisper-tiny` snapshot `d90ca5fe…` | https://huggingface.co/Systran/faster-whisper-tiny | `model.bin` 75,538,270 B, `dcb76c65…` + config/tokenizer/vocab |
| `Systran/faster-whisper-tiny.en` snapshot `0d3d19a3…` | https://huggingface.co/Systran/faster-whisper-tiny.en | exploratory English probe; `model.bin` 75,537,502 B, `1a5afae0…` |
| `jfk.wav` public-domain human sample | https://raw.githubusercontent.com/ggerganov/whisper.cpp/master/samples/jfk.wav | 352,078 B, `59dfb9a4…` (exploratory only) |
| synthetic SAPI en/zh WAVs | local Windows SAPI (Huihui/Zira) TTS 16 kHz mono PCM16 | `sapi-en-open-settings.wav` 113,166 B `024d99d9…`; zh 152,366 B `042d2f6b…`; two-turn 235,564 B `1011b157…` |

Exact files, revisions, sizes and hashes: [evidence/model-manifest.json](evidence/model-manifest.json).
Model wheels installed in the external venv: sherpa-onnx 2.0.4, onnxruntime
1.32.0, faster-whisper 1.2.1, ctranslate2 4.9.5, sounddevice 0.5.6, numpy 2.6.0,
av 19.1.0, psutil 7.2.2, pytest 9.1.1 (see requirements.txt).
Optional loopback-only package installed in the external venv for the manual
WASAPI evidence: **soundcard 0.4.6** (pinned in `requirements-optional.txt`,
never required by core or default tests). Winsound is Windows stdlib.
Runtime: Python 3.14.4, Windows 11 10.0.26200, RTX 4060 Laptop 8,188 MiB,
driver 610.62.

### Upstream license notes (checked 2026-12-30; informational, not legal advice)

No model binaries are stored in or redistributed by this repository; every
model is downloaded by the user from its upstream URL into an external cache.
Keep upstream license/notice files when redistributing independently.

- **Silero VAD** (`silero_vad.onnx`): upstream
  [snakers4/silero-vad LICENSE](https://github.com/snakers4/silero-vad/blob/master/LICENSE)
  is MIT (`Copyright (c) 2020-present Silero Team`); the ONNX file is the
  listed sherpa-onnx release artifact.
- **sherpa-onnx streaming zipformer small bilingual zh-en 2023-02-16**: the
  k2-fsa/sherpa-onnx repository LICENSE is Apache-2.0 and the same-name
  [sherpa-ncnn Hugging Face sibling](https://huggingface.co/csukuangfj/sherpa-ncnn-streaming-zipformer-small-bilingual-zh-en-2023-02-16)
  model card declares `license: apache-2.0`. Caveat: the downloaded
  sherpa-onnx release archive itself contains no LICENSE/model card; confirm
  terms with upstream before redistributing. Only its int8 encoder/decoder/
  joiner/tokens files are used.
- **Systran/faster-whisper-tiny and tiny.en**: their Hugging Face model cards
  (API `cardData.license=mit`, README front matter `license: mit`) declare MIT;
  the cards describe them as conversions of `openai/whisper-tiny` /
  `openai/whisper-tiny.en` to CTranslate2. Both revisions are recorded in the
  manifest; only tiny is in the evidence table above (tiny.en was exploratory).

License metadata sources and caveats are repeated per model in
[evidence/model-manifest.json](evidence/model-manifest.json). The manifest
previously had a Silero note only; sherpa and Whisper license metadata were
added after review.

## Real inference evidence (committed under evidence/)

All five GPU runs were explicit `--device cuda --gpu-budget-mib 3072` with
`faster-whisper tiny float16`, Silero VAD, chunk 100 ms, partial interval
300 ms, partial minimum 500 ms, admission closed (simulated full lane) and
then opened once after final to admit the merged text, unless noted. Wall times
are unpaced unless marked paced: 3.535–7.36 s of WAV processed in 0.65–0.86 s
wall unpaced; the paced run processed 3.535 s in 3.501 s wall. The six
summaries were regenerated on 2026-12-30 with the post-review code.

| Evidence file | Input -> final recognized text | Events / acks | Latency (ms, partial count / p50 / p95 / max; final) | Load ms | VRAM delta load / peak (MiB, whole-GPU) | RSS MiB |
| --- | --- | --- | --- | --- | --- | --- |
| [gpu-faster-whisper-tiny-sapi-en-merge.json](evidence/gpu-faster-whisper-tiny-sapi-en-merge.json) | en TTS 3.535 s -> `Please open the settings and check the network status.` | 7 partials + final; Queued→Updated×6→Finalized; dispatched round text = final | 8 / 29.492 / 282.136 / 282.136; final 57.943 | 4332.575 | +186 / 236 | 774.03 |
| [gpu-faster-whisper-tiny-sapi-en-paced-merge.json](evidence/gpu-faster-whisper-tiny-sapi-en-paced-merge.json) | same WAV, paced real-time replay 3.501 s wall | same; p50 27.379, p95/max 229.792; final 45.443 | 8 / 27.379 / 229.792 / 229.792; final 45.443 | 1842.275 | +179 / 229 | 773.08 |
| [gpu-faster-whisper-tiny-sapi-zh-merge.json](evidence/gpu-faster-whisper-tiny-sapi-zh-merge.json) | zh TTS 4.76 s, two VAD segments -> `請幫我打開設置`, `然後查看網絡狀態` (tiny outputs Traditional script; semantic match) | 9 partials + 2 finals; each Queued→Updated…→Finalized; two rounds admitted with final texts | 11 / 25.420 / 236.839 / 236.839; final 2, mean 41.434, p50 38.146, max 44.722 | 4102.619 | +178 / 228 | 775.15 |
| [gpu-faster-whisper-tiny-two-turn-barge-redirect.json](evidence/gpu-faster-whisper-tiny-two-turn-barge-redirect.json) | synthetic two-turn en 7.36 s, admission open, `--barge-in redirect` -> finals correct: `Please open the settings and check the network status.` and `Please turn off the Bluetooth adapter.` | partial 1001#1 `Accepted` round1; later Duplicate; at second speech onset `Redirected` supersedes [1001], cancelled_rounds [1]; partial 1002#1 `Accepted` round2; later Duplicate | 14 / 25.560 / 275.898 / 275.898; final 2, mean 42.881, p50 34.609, max 51.153 | 6094.594 | +178 / 228 | 776.16 |
| [gpu-faster-whisper-tiny-two-turn-barge-stop.json](evidence/gpu-faster-whisper-tiny-two-turn-barge-stop.json) | same two-turn WAV, admission open, `--barge-in stop` | partial 1001#1 `Accepted` round1; at second speech onset `Stopped` reason `voice_stop`; one estop; all new-utterance partials/final `Rejected(estopped)`; only one dispatched request | 14 / 25.843 / 259.241 / 259.241; final 2, mean 38.421, p50 30.407, max 46.436 | 9153.171 | +178 / 228 | 776.04 |
| [cpu-sherpa-zipformer-int8-sapi-en-merge.json](evidence/cpu-sherpa-zipformer-int8-sapi-en-merge.json) | en TTS 3.535 s, explicit sherpa int8 CPU -> final `PLEASE OPEN THE SETTINGS AND CHECK THE NETWORK STATUS` (uppercase model style) | 8 partials + final; Queued→Updated×7→Finalized; merged round admitted with final text | 85 per-chunk decode ops / 0.046 / 6.637 / 21.694; final 6.452 | 752.422 | not applicable (explicit CPU) | 145.73 |
| [loopback-wasapi-sapi-en-sherpa.json](evidence/loopback-wasapi-sapi-en-sherpa.json) | synthetic SAPI TTS WAV played via winsound to default speaker, captured by soundcard WASAPI loopback (4.5 s, 72,000 frames, 45 chunks) -> real sherpa CPU final exact `PLEASE OPEN THE SETTINGS AND CHECK THE NETWORK STATUS` | 8 partials + final; Queued→Updated×7→Finalized; post-run admission starts round 1 with final | 85 decode ops / 0.045 / 8.354 / 14.945; final 8.505 | 846.339 | not applicable (WASAPI loopback, CPU sherpa) | 154.38 |

RSS includes interpreter + loaded model + worker (measured via psutil).
Whole-GPU VRAM delta is `nvidia-smi memory.used` after load minus before-load
baseline on the whole GPU; other GPU clients on this shared machine changed
the baseline between runs (regenerated evidence: 1071–1078 MiB; earlier runs
observed 1096–2475 MiB). Across regenerated runs load delta was 178–186 MiB
and observed peak 228–236 MiB (earlier smoke observed 254/291); this is a
coarse shared-GPU signal, not per-process VRAM.

Post-review evidence checks: all six `stats.queue.max_len_observed` fields are
the real observed high-water mark `1` (with `max_events: 64`, `current_len: 0`
and offered == queued == drained == emitted events because `auto_drain=True`);
the previous `64` was capacity mislabeled as a peak and is gone. All six show
`host.expired_pending: 0` for these short (sub-TTL) runs; the separate TTL
tests cover expiry. `source.provenance` is the explicit `--provenance` label
passed by the caller (synthetic local SAPI TTS) and is an assertion, not
content validation; the WAV SHA-256 fields match `evidence/model-manifest.json`.
Summaries include the host-local `stats.process.pid` (no path/account); strip
it if evidence policy forbids runtime IDs.

Budget refusal: `--gpu-budget-mib 64` refuses before load with
`budget_below_required` (required 512), verified by
`test_gpu_budget_refusal_is_typed_and_never_falls_back_to_cpu`; no model was
loaded and no CPU run happened. CUDA failures are typed with no CPU fallback:
without `--cuda-libs-dir` the real reviewer run loaded the model then the first
inference raised `AsrUnavailable(cuda_inference_failed)` (error `Library
cublas64_12.dll is not found or cannot be loaded`); failures during import/
device count/model load raise `cuda_runtime_unavailable` or `cuda_unavailable`
instead. All successful CUDA runs used `--cuda-libs-dir` pointing at existing
PyTorch CUDA 12 DLLs.

### Confidence, accuracy and known gaps

- English synthetic TTS was recognized exactly by faster-whisper tiny after
  full utterance; Chinese synthetic TTS was recognized correctly in Traditional
  Chinese characters (encoding/script mismatch, not word error).
- Chinese TTS was split by Silero into two utterances; both merged separately
  (IDs 1001, 1002) and both final texts were admissible. This reflects VAD
  endpoint segmentation, not sentence understanding.
- Exploratory JFK 11 s public sample: whole-file tiny transcription was exact
  at 0.38 s (with the first warmup call; 0.06 s warm), but the **VAD-segmented
  streaming pipeline** with tiny produced poor short-segment partials/finals
  (tiny loses context after segment resets). This is not used as the positive
  evidence set; short multi-turn public speech remains a quality limitation.
- sherpa int8 CPU got the single English sentence exactly after VAD
  segmentation (single segment) but its second short segment in the two-turn
  exploratory redirect run degraded (`PLEASE TURN OFF THE BLUE THE DEPAR...`);
  zh accuracy on one sampled utterance was weak. It is a real local CPU
  streaming option, not a quality-equivalent replacement for GPU tiny.
- Confidence is uncalibrated exp(mean avg_logprob); sherpa emits null.
- No echo cancellation, acoustic barge-in speech detection-quality tuning,
  speaker diarization, hotwords, punctuation restoration, persistence or
  recovery are implemented. VAD speech onset triggers barge-in; false VAD
  onsets would redirect/stop too. This front end is trusted local input, not a
  security boundary. Audio resampler is linear (prototype quality), input is
  limited to 16 kHz target / 60 s / 64 MiB WAV, utterances capped at 20 s
  worth of fed speech (stats count the cap; not validated against attacks).

## Timed microphone capture (`run-microphone`)

`python -m local_audio run-microphone` now connects the previously caller-less
`audio.microphone_chunks` (real `sounddevice.InputStream`, blocking reads) to
the same `LocalAudioWorker` pipeline as `run-wav`:

```
run-microphone:
  args.input_device --(microphone_chunks, in-memory float32 mono chunks only)-->
    worker.submit_chunk(chunk) per chunk ... worker.finish()
      -> LocalAudioPipeline (Silero/Energy VAD -> ASR backend -> typed partial/final)
      -> BoundedTranscriptQueue -> VoiceBridge -> VoiceGateMirror -> VoiceHostMirror
  -> same event/ack/stats summary builder and JSONL/stats/summary outputs as run-wav
```

Shared worker options are the same as `run-wav` (`--asr`, explicit `--device
cuda|cpu`, `--model`, `--gpu-budget-mib`, `--cache-dir`, `--vad`, `--language`,
`--chunk-ms`, partial/ttl/queue/pending/utterance limits, `--admission` open|closed,
`--barge-in` none|redirect|stop, `--first-utterance-id`, `--compute-type`,
`--num-threads`, `--beam-size`, `--partial-beam-size`, `--local-files-only`).
Unqualified `--device` remains the **compute** device (cuda/cpu); the sounddevice
input index is the separate `--input-device` option (default `None` = OS default
input). `--seconds` defaults to **5.0** and must be finite, > 0 and <= 60
(`MAX_MICROPHONE_SECONDS`); `--chunk-ms` must be a positive integer (100 ms
default gives 1600-frame float32 mono chunks at 16 kHz). `--provenance` is an
optional caller assertion, never validated from audio.

Outputs: `--summary-out` (same schema `hyperreactor.local_audio.run_summary/1`),
`--stats-out`, `--jsonl-out`, plus the summary JSON on stdout. `run_wav` and
`run_microphone` share `_stream_worker_chunks`, `_summarize`, `_finish_run` and
output writing, so partial/final events, bridge acks, admission-after-run,
dispatched requests and statistics are serialized by the same code. The
microphone summary source is honest: `kind: "microphone_chunks"`, `id:
"microphone:default"` or `"microphone:input-device=N"`, `device` is the
requested input index or null, `source_rate_hz: 16000`, `source_channels: 1`,
`source_frames == processed_samples == captured frames`, `duration_us`,
`chunks`, `requested_seconds`, `capture_seconds`, `raw_audio_saved: false`; it
has **no** `sha256`/`bytes` keys because no audio bytes are saved. The run
block has `seconds`, `input: "sounddevice.InputStream microphone_chunks"` and
`pace: false` in addition to the shared options. No raw sample array is
printed, logged, included in any return/output artifact, or written to disk.

**Typed failures, no fallback, nonzero exit.** `microphone_chunks` validates
arguments before importing sounddevice, then raises `MicrophoneError` with
`to_dict() = {"event":"error","error":"microphone_error","code":...,"message":...,"details":...}`:
`invalid_capture_duration`, `capture_duration_too_long` (>60 s),
`invalid_chunk_ms`, `invalid_sample_rate`, `sounddevice_unavailable`,
`microphone_open_failed` (construction/enter), `microphone_read_failed` (read
or invalid block) and `microphone_read_empty` (stops instead of looping or
substituting audio). The CLI catches it, prints only that typed JSON error and
exits **5** (ASR errors remain exit 4); no summary/stats/JSONL files are written,
no final is synthesized, and `read_wav_pcm16`/WAV/synthetic fallback is never
invoked. On a mid-stream failure, partial audio already yielded stays only in
worker memory and is not persisted or included in the error. A real InputStream
that is unavailable/denied/muted for permission raises the typed error and
never reports `ok: true`.

**Testing split.** Default `test_microphone.py` (10 tests) uses an injected fake
`sounddevice` module and `tmp_path` cwd only: 5 `probe_microphone` tests plus 5
`run-microphone` tests (fake synthetic tone PCM → `microphone_chunks` → fake
`LengthBackend` + EnergyVad worker → partial/final/gate acks; CLI JSON/JSONL/stats
files only; entry/read failure parametrized typed exit-5/no-output/no-fallback;
duration/chunk/empty-read validation). The optional real-model test
`test_real_sherpa_cpu_run_microphone_fake_sounddevice_synthetic_tts_to_final`
(in `test_real_models.py`, requires `HR_LOCAL_AUDIO_CACHE`) injects the synthetic
SAPI TTS float PCM through the same fake sounddevice module and runs real Silero
VAD + real sherpa CPU + gate; it got the exact final sentence and wrote only the
three requested JSON/JSONL/stats files. It is not a physical-microphone claim.
**Real microphone end-to-end remains hardware/acoustics-limited:** the real
`microphone_chunks` path had already opened a microphone only in the earlier
probe (statistics only), no physical speech/microphone run was recorded in this
pass, and live-mic speech accuracy, echo, sensitivity and OS permission UX still
need a safe real-hardware manual run. `run-microphone` never falls back to WAV
or synthesized audio, so a failed device cannot masquerade as a successful run.

### Optional WASAPI loopback (`--input-source loopback`)
> **Privacy / quiet-output warning.** WASAPI loopback captures every sound
> rendered to the selected default output — our synthetic playback plus
> notifications, other applications, calls or media. Use it only in a quiet,
> owned output context where all captured audio is synthetic or public; never
> run it over private content, and never commit real loopback transcripts or
> raw captures. The committed evidence is a sanitized summary/probe from
> synthetic SAPI TTS only; raw samples are never saved or returned.


On Windows, `run-microphone` can lazily use the optional open-source
[`soundcard`](https://pypi.org/project/soundcard/) 0.4.6 WASAPI loopback path
instead of `sounddevice` microphone input:

```
python -m local_audio probe-loopback --seconds 4.5 --play-wav synthetic.wav
# -> stats only: opened/frames/capture_seconds/rms_dbfs/peak/raw_audio_saved, exit 5 on typed failure
python -m local_audio run-microphone --input-source loopback --play-wav synthetic.wav \
  --asr sherpa --device cpu --cache-dir "$HR_LOCAL_AUDIO_CACHE" --language en \
  --seconds 4.5 --chunk-ms 100 --partial-interval-ms 300 --partial-min-audio-ms 300 \
  --admission closed --summary-out loopback.json --stats-out loopback-stats.json --jsonl-out loopback.jsonl
```

- `loopback` is imported only inside capture/probe functions (no import-time
  hardware access); `soundcard==0.4.6` is pinned in `requirements-optional.txt`,
  NOT in core `requirements.txt`. Default unit tests inject fake soundcard and
  winsound modules and never require the dependency or real audio hardware.
- `loopback_chunks` resolves `soundcard.default_speaker()`, requests
  `get_microphone(id=speaker.id, include_loopback=True)`, refuses any endpoint
  whose `isloopback` is not true, records stereo float32 at 16 kHz (blocksize =
  chunk_ms), mean-downmixes to mono chunks and yields them in memory. With
  `--play-wav` it lazily imports winsound and starts `PlaySound(path,
  SND_FILENAME | SND_ASYNC)` only after the recorder opens, then purges playback
  in `finally`; missing file/playback errors are typed. The WAV is only a
  synthetic/public playback stimulus, never an ASR fallback. `--play-wav` is
  rejected when `--input-source microphone`; `--input-device` is rejected for
  loopback (it captures the default speaker endpoint).
- Source summary is honest: `kind: "wasapi_loopback"`, `id:
  "loopback:default-speaker"`, `device: null`, `raw_audio_saved: false`, no
  `sha256`/`bytes`, same frame/chunk/seconds accounting; `run.input` =
  `"soundcard WASAPI loopback default speaker"`, `run.playback` =
  `"winsound async synthetic/public WAV"` (or `"none"`). No raw sample data is
  saved, printed, logged or serialized. Probe returns only RMS/peak/frame stats.
- Typed `LoopbackError` (subclass of `MicrophoneError`; JSON `error:
  "loopback_error"`, CLI exit **5**, never falls back to physical microphone/
  WAV/synthetic): `invalid_capture_duration`, `capture_duration_too_long`,
  `invalid_chunk_ms`, `invalid_sample_rate`, `soundcard_unavailable`,
  `loopback_playback_unavailable`, `loopback_playback_file_missing`,
  `loopback_device_unavailable`, `loopback_open_failed`,
  `loopback_playback_failed`, `loopback_read_failed`, `loopback_read_empty`.
- **Actual evidence** (manual real-hardware run on this Windows machine, not a
  default test): synthetic SAPI TTS WAV (`sapi-en-open-settings.wav`,
  hash `024d99d9…` in manifest) was played via winsound to the
  default speaker while soundcard WASAPI loopback captured 4.5 s / 72,000 frames
  / 45 chunks (probe RMS −12.44 dBFS, peak 0.99255). Real Silero VAD + real
  sherpa CPU int8 produced 8 partials and exact final
  `PLEASE OPEN THE SETTINGS AND CHECK THE NETWORK STATUS`; `Queued→Updated×7→
  Finalized`, post-run admission started round 1 with that final; wall
  4615.9 ms (includes 4.5 s capture; load 846.3 ms; RSS 154.4 MiB; CPU explicit,
  no VRAM); queue peak 1, expired pending 0. Evidence:
  [loopback-wasapi-sapi-en-sherpa.json](evidence/loopback-wasapi-sapi-en-sherpa.json),
  [loopback-wasapi-probe.json](evidence/loopback-wasapi-probe.json).
- **Limits**: verified only on this machine/default speaker route with synthetic
  TTS; other machines, non-default endpoints, muted output, exclusive-mode/DRM
  protected apps or missing soundcard yield typed failures (never fallback).
  Physical-microphone speech accuracy remains unverified; faster-whisper GPU
  loopback was not separately run (sherpa CPU real backend was).

## Reproduce

Use an external cache (no secrets, no paid APIs; network only for the model
downloads listed above). The three environment variables are:

- `HR_LOCAL_AUDIO_CACHE`: external cache root containing `venv/`, `models/`
  and synthetic `audio/` (required by real-model tests and CLI model lookup).
- `HR_AUDIO_CUDA_LIBS_DIR`: directory holding CUDA 12 `cublas64_12.dll` and
  cuDNN 9 DLLs for CTranslate2 (required for CUDA runs/tests; ignored/optional
  for pure CPU tests). In this environment it was the existing PyTorch cu126
  `torch/lib`.
- `HR_AUDIO_GATE_PROBE`: path to the compiled Rust JSONL probe executable
  (required for `test_rust_conformance.py` / a green 83-test count; without it
  that test is skipped). After the Cargo build below, on POSIX shells set
  `export HR_AUDIO_GATE_PROBE="$HR_LOCAL_AUDIO_CACHE/cargo-target/debug/examples/local_audio_voice_probe.exe"`;
  PowerShell: `$env:HR_AUDIO_GATE_PROBE = "$env:HR_LOCAL_AUDIO_CACHE\cargo-target\debug\examples\local_audio_voice_probe.exe"`.

### Test matrix (pytest collection after run-microphone addition)

| File / group | Tests | Coverage |
| --- | ---: | --- |
| `test_events.py` | 18 | Transcript/ControlEvent schema, JSON round-trip, frozen types, TTL fields, invalid input boundaries. |
| `test_gate.py` | 15 | Checked gate construction, VoiceState merge/bound/final closure, Host mirror acks, Redirect/Stop, revocation, queue_full. |
| `test_audio.py` | 6 | WAV decode/resample/bounds, chunking/pacing, deterministic EnergyVad. |
| `test_pipeline.py` | 23 | Partial revisions, Host-mirror TTL at admission, queue peak/bound, paused consumer, barge-in, permission withdrawal, **control TTL expiry/boundary/replay**, **worker final TTL before admission**. |
| `test_serve_jsonl.py` | 2 | Resident JSONL transport: two transcribes succeed with equal results and fresh sessions; missing file error does not poison next request. |
| `test_microphone.py` | 10 | **Fake sounddevice only, never real hardware**: 5 probe tests (default + explicit device, 0.5 s/8000 frames, RMS/peak stats, JSON stats-only, no files/raw samples, query/enter/read typed `opened=false` and `raw_audio_saved=false`) + 5 run-microphone tests (fake-device PCM → fake LengthBackend/EnergyVad worker → partials/final/gate acks; CLI outputs JSONL/stats/summary only; typed nonzero device enter/read failures with no fallback/output files; duration/chunk/empty-read validation). |
| `test_loopback.py` | 4 | **Fake soundcard/winsound only, never real hardware/audio**: loopback chunks downmix stereo float PCM and start/purge synthetic WAV playback; stats-only probe; major typed LoopbackError paths (missing dependency, no speaker, non-loopback endpoint, open/read/empty/playback failures, invalid args) with no fallback; CLI loopback full chain (fake adapter+fake worker) outputs wasapi_loopback summary/JSONL/stats, plus CLI typed failure exit 5/no outputs. |
| **unit subtotal (no env/models)** | **78** | Offline, fast, no microphone or audio-device permissions/dependencies. |
| `test_real_models.py` | 8 | Optional real models (skip without `HR_LOCAL_AUDIO_CACHE`/CUDA libs): GPU tiny en/zh, CPU sherpa, budget refusal/explicit device, CPU+GPU serve-jsonl two-request reuse, **real CPU sherpa + Silero fed by fake sounddevice synthetic TTS PCM through `run-microphone`**. |
| `test_rust_conformance.py` | 1 | Optional compiled Rust probe via `HR_AUDIO_GATE_PROBE`: 125 commands, 18 gate + 107 state checks, 0 mismatches. |
| **full pytest total** | **87** | 78 unit + 8 real + 1 probe, all env set; **87 passed in 16.67 s** on the loopback pass. Actual WASAPI loopback hardware evidence was a separate manual CLI run (not default pytest); default tests use fake soundcard/winsound. Existing Rust `voice_control` is separate: 27 passed on `de82c09c` (25 on pre-merge `1bd88797`). |

Example setup (POSIX shell; substitute your own external directories):

```sh
export HR_LOCAL_AUDIO_CACHE=/path/to/external/local-audio-cache
export HR_AUDIO_CUDA_LIBS_DIR=/path/to/cuda12-libs   # cuBLAS 12 + cuDNN 9 DLL dir
export HR_AUDIO_GATE_PROBE="$HR_LOCAL_AUDIO_CACHE/cargo-target/debug/examples/local_audio_voice_probe.exe"

# unit tests, no models/hardware/env required: 78 passed
python -m pytest -q tools/local_audio/tests/test_events.py tools/local_audio/tests/test_gate.py \
  tools/local_audio/tests/test_audio.py tools/local_audio/tests/test_pipeline.py \
  tools/local_audio/tests/test_serve_jsonl.py tools/local_audio/tests/test_microphone.py \
  tools/local_audio/tests/test_loopback.py

# all tests with the three env variables set: 87 passed (78 unit + 8 real + 1 Rust probe)
python -m pytest -q tools/local_audio/tests
# without optional env/files the real-model and Rust-probe tests skip; unit tests never open real hardware

# GPU merge demo then post-finish admission (simulated full voice lane)
python -m local_audio run-wav "$HR_LOCAL_AUDIO_CACHE/audio/sapi-en-open-settings.wav" \
  --asr faster-whisper --device cuda --model tiny --gpu-budget-mib 3072 \
  --cache-dir "$HR_LOCAL_AUDIO_CACHE" --cuda-libs-dir "$HR_AUDIO_CUDA_LIBS_DIR" \
  --language en --chunk-ms 100 --partial-interval-ms 300 --partial-min-audio-ms 500 \
  --barge-in none --admission closed --provenance "synthetic local SAPI TTS (caller assertion)" \
  --summary-out out.json --jsonl-out out.jsonl

# GPU barge-in redirect / stop on the two-turn synthetic WAV
python -m local_audio run-wav "$HR_LOCAL_AUDIO_CACHE/audio/sapi-en-two-turns.wav" ... \
  --barge-in redirect --admission open --summary-out barge.json
python -m local_audio run-wav "$HR_LOCAL_AUDIO_CACHE/audio/sapi-en-two-turns.wav" ... \
  --barge-in stop --admission open --summary-out stop.json

# CPU-only explicit streaming backend (no --device cuda)
python -m local_audio run-wav "$HR_LOCAL_AUDIO_CACHE/audio/sapi-en-open-settings.wav" \
  --asr sherpa --device cpu --cache-dir "$HR_LOCAL_AUDIO_CACHE" --language en \
  --partial-interval-ms 300 --partial-min-audio-ms 300 --admission closed \
  --summary-out sherpa.json

# timed microphone capture -> worker (real InputStream; no raw audio saved/printed)
# --input-device is the sounddevice input index; --device above is compute cuda|cpu.
# Run on a quiet synthetic/public source if you plan to keep output; real mic
# transcripts are not to be committed as evidence. 0 < seconds <= 60, default 5 s.
python -m local_audio run-microphone --asr sherpa --device cpu \
  --cache-dir "$HR_LOCAL_AUDIO_CACHE" --language en --input-device 1 \
  --seconds 5 --chunk-ms 100 --partial-interval-ms 300 --partial-min-audio-ms 300 \
  --admission closed --provenance "manual real microphone run (caller assertion)" \
  --summary-out mic-summary.json --stats-out mic-stats.json --jsonl-out mic-events.jsonl
# success prints the same run summary shape; device failure -> exit 5 typed JSON error,
# no summary files written, no WAV/synthetic fallback

# microphone stats only (no raw audio saved); returns opened/error JSON
python -m local_audio probe-microphone --seconds 0.5
python -m local_audio probe-env
```

`run-wav --provenance` is a **caller assertion** recorded in the summary; it
is not verified from file contents. Omitted, the summary says the provenance
is unverified. The committed evidence runs passed an explicit synthetic-TTS
label and their WAV hashes match the manifest.

`python -m local_audio` commands run with `tools/local_audio` on PYTHONPATH
(run from that directory or install nothing: `python -m local_audio ...` from
`tools/local_audio`; tests add the package path through conftest).

Resident stats / co-residency interface:

```sh
# long-lived worker; JSONL commands on stdin, JSON responses on stdout
python -m local_audio serve-jsonl --asr faster-whisper --device cuda --model tiny \
  --gpu-budget-mib 3072 --cache-dir "$HR_LOCAL_AUDIO_CACHE" --cuda-libs-dir "$HR_AUDIO_CUDA_LIBS_DIR" --language en
# send: {"op":"stats"}  -> {"event":"stats","stats":{... vram, latency_ms, process ...}}
# send: {"op":"transcribe","wav":"<synthetic-or-public wav>","pace":false}
# send: {"op":"shutdown"}
```

`serve-jsonl` supports **multiple `transcribe` requests in one process**
without reloading the ASR model. The loaded backend is the only object shared
between requests: after `ready` (and after every completed or failed
`transcribe`), the next `transcribe` builds a fresh VAD, pipeline, bounded
queue, bridge and host mirror around that same backend. A completed request
flushes and closes its pipeline; that closed VAD/pipeline is never reused
(earlier revision `617c1892` reused it and raised `PipelineClosedError` on the
second request). Requests are independent sessions: utterance ids restart at
`first_utterance_id`, pending/estopped/host round state does not leak between
requests, and backend latency counters accumulate across them. `run-wav`
remains one-shot. Regression tests: deterministic
`test_serve_jsonl.py` (same fake backend, two requests equal 1 final /
Queued→Updated…→Finalized acks, distinct pipelines/VADs) and real CLI
`test_real_models.py::test_real_serve_jsonl_two_transcribes_same_resident_sherpa_backend`
(two consecutive transcribe requests to one `serve-jsonl` subprocess: same
8 partials + final text, same acks, same load time/pid, backend final latency
count accumulates).

`LocalAudioWorker.stats()` / `serve-jsonl` `stats` returns top-level `asr`,
`model`, `device`, `compute_type`, `device_policy`, `gpu_budget_mib`,
`gpu_required_min_mib`, `gpu_preflight`, `vram` (total/system_used/free/
baseline_used/after_load_used/delta_load_mib/delta_now_mib/
delta_peak_observed_mib), `latency_ms.partial|final` (count/last/mean/p50/p95/
max), `process` (rss_mib, cpu_user_s, cpu_system_s, num_threads), `pipeline`,
`queue`, `bridge`, `host` (active/pending ids, dispatched count, estopped,
rights). GPU refusal is the constructor/preflight `GpuBudgetExceeded` typed
error before spending VRAM; the JSONL process exits with error JSON and code 4
on startup refusal. Co-residency with the OCR worker is not yet measured.

### Rust cross-language probe

```sh
CARGO_TARGET_DIR="$HR_LOCAL_AUDIO_CACHE/cargo-target" cargo build --locked --offline \
  --manifest-path kernel/Cargo.toml --example local_audio_voice_probe
python tools/local_audio/rust_conformance.py \
  --probe "$HR_AUDIO_GATE_PROBE" \
  --report "$HR_LOCAL_AUDIO_CACHE/rust-conformance.json"
CARGO_TARGET_DIR="$HR_LOCAL_AUDIO_CACHE/cargo-target" cargo test --quiet --locked --offline \
  --manifest-path kernel/Cargo.toml --test voice_control -- --test-threads=1
```

Observed on merged HEAD `de82c09c`: conformance `125 commands_sent, 18 gate_checks,
107 state_checks, 0 mismatches` ([evidence/rust-conformance.json](evidence/rust-conformance.json));
`voice_control`: **27 passed; 0 failed** in 1.68 s. The pre-merge repair
commit `1bd88797` had `25 passed; 0 failed` in 1.47 s; merging main added two
queued-recipient tests to `kernel/tests/voice_control.rs`. Build warnings are
pre-existing in untouched kernel files; our example compiled clean.

## Handoff / next steps

- **Beneficiary**: HyperReactor voice front-end contributors needing a local
  capture/VAD/ASR prototype that respects existing VoiceGate partial/final/
  Stop/Redirect semantics without touching wire/vision work. The tool covers
  real WAV chunk replay (`run-wav`), real sounddevice microphone capture
  (`run-microphone`, default), optional lazy `soundcard` WASAPI loopback of the
  default speaker (`run-microphone --input-source loopback --play-wav`),
  stats-only probes, and a resident `serve-jsonl` worker; evidence and tests
  are documented above.
- **Must stay intact**: Rust Host authority (this is a Python mirror/prototype,
  not the Host); live permission checks at admission (revocation while pending/
  before commit must reject with no dispatch); bounded pending queue and
  transcript backlog with the prototype-local half-open TTL recheck before
  pending admission (documented as stricter than current Rust Host, not
  equivalent) and real `max_len_observed` statistics; no-retroactive-final
  dedupe; only named voice rounds cancelled by Redirect; deterministic local
  Stop with one estop; typed device/GPU-budget failures with **no silent CPU/
  physical-mic/WAV/synthetic fallback**; no model binaries, private audio, raw
  samples, paths or accounts in the repository. `soundcard==0.4.6` is optional
  (`requirements-optional.txt`) and lazy-imported; default tests use fake
  soundcard/winsound and never open real hardware or play real audio.
- **Verified state (2026-12-30)**: 87 pytest tests passed with the three env
  variables (78 unit incl. fake WAV/microphone/loopback paths, 8 optional real
  model tests, 1 compiled Rust probe; `voice_control` 27 passed separately);
  GPU faster-whisper tiny and CPU sherpa evidence regenerated with real queue
  peak 1; physical-microphone probe opened once with stats only; real sherpa
  CPU + Silero `run-microphone` test fed by fake sounddevice synthetic TTS;
  **real WASAPI loopback** of synthetic SAPI TTS WAV through winsound on this
  machine's default speaker produced the exact final with real Silero + sherpa
  CPU (4.5 s / 72,000 frames; wall 4615.9 ms; RSS 154.4 MiB; `wasapi_loopback`,
  `raw_audio_saved=false`; sanitized evidence `loopback-wasapi-sapi-en-sherpa.json`
  and `loopback-wasapi-probe.json`).
- **Remaining risks / unverified**: host mirror is a pinned subset, not an
  independent Host; full Rust Host + live ASR integration was not performed
  and PR #201/#207 integration paths are untouched; physical-microphone speech
  -> VAD -> ASR accuracy, noise/echo/permission UX remain unverified (only
  stats-only manual mic probe and fake-device full chains exist); WASAPI
  loopback was verified only on this machine's default speaker route with
  synthetic TTS — other machines/drivers, non-default endpoints, muted/
  exclusive-mode/DRM-protected audio and **faster-whisper GPU loopback** were
  not tested; loopback captures all default-output application sounds and must
  be used only with quiet/owned synthetic or public audio (never commit real
  loopback transcripts); joint OCR co-residency is not in committed evidence;
  tiny short-segment quality/traditional-script output, sherpa second-segment/
  zh errors, uncalibrated confidence; first-partial immediate admission means
  only still-pending partials actually merge (no retroactive final); barge-in
  is VAD-onset, not echo-aware; long-running thermal/CPU, echo cancellation,
  speaker diarization and adaptive endpointing are not implemented; soundcard/
  winsound loopback is Windows-only optional scope.
