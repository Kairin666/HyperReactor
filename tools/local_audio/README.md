# Local audio streaming prototype (VAD + streaming ASR + VoiceGate bridge)

Independent Python 3.14 tool on branch `dsh/local-audio-stream` (base `3ec81e0d`).
It turns real chunked audio into typed partial/final transcript events and maps
them onto the existing `VoiceGate` semantics. **It is a local front-end
prototype, not a HyperReactor wire feature and not authority**: it adds no
grants, does not call a model API, does not persist transcripts and does not
change Rust host defaults, wire formats or model routes. No push or pull
request is made from this branch.

Open PRs checked before editing: #207 (pending voice binding to receiving
Trigger) and #201 (`ProgramCtx::stage_audio` / `voice_indication`). This work
does not modify their files; only new Python files under `tools/local_audio/`,
one new example `kernel/examples/local_audio_voice_probe.rs` and one new public
document are added.

## What is real and what is not

| Piece | State in this prototype |
| --- | --- |
| Real WAV input | `run-wav` decodes 16 kHz PCM16 WAV and feeds real chunks (paced replay optional). Evidence uses synthetic local SAPI TTS and hash-manifested samples; no audio binary is committed. |
| Real Windows microphone | `probe-microphone` opened the default laptop microphone array and captured 0.5 s (8000 frames) returning only RMS/peak statistics; **no raw microphone audio was written, returned or used as ASR evidence**. See [evidence/microphone-probe.json](evidence/microphone-probe.json). `microphone_chunks()` exists for live capture, but live microphone -> VAD -> ASR accuracy is **not verified**. |
| Loopback | Not verified. Attempting the candidate "Input (Senary Audio output)" WDM-KS device returned `Blocking API not supported yet`; recorded in the probe evidence. |
| Local VAD | **Real Silero VAD ONNX** through sherpa-onnx `VoiceActivityDetector`, CPU, 512-sample frames (masked public release model, no weights in repo). Deterministic RMS `EnergyVad` is test-only and labelled `energy_rms`, never presented as a learned VAD. |
| Streaming ASR (GPU) | **Real faster-whisper 1.2.1 + CTranslate2 4.9.5**, `Systran/faster-whisper-tiny` float16 on RTX 4060 Laptop 8 GB, explicit `--device cuda --gpu-budget-mib 3072`. Growing-buffer re-decoding gives revised partials; not internal token streaming. |
| Streaming ASR (CPU) | **Real sherpa-onnx 2.0.4** streaming zipformer small bilingual zh-en int8, explicitly `--device cpu`; true per-utterance incremental decoder state. sherpa's PyPI wheel is CPU-only here and `device=cuda` is refused, never switched to CPU silently. |
| VoiceGate mapping | Pure checked construction and pending/final/dedupe state are compared field-by-field with compiled Rust `VoiceGate`/`VoiceState` (125 commands, 0 mismatches). Host ack/admission effects are exercised through a small Python host mirror pinned to documented Rust semantics; the existing Rust `voice_control` suite (25 tests) passes unchanged on this worktree. **No full Rust Host + live ASR integration was performed.** |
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
    cli.py         python -m local_audio run-wav | serve-jsonl | probe-*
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
`BoundedTranscriptQueue.drain(now)` drops expired entries. The gate/Host accept
`at_us` as data and do not themselves re-check freshness.

## VoiceGate mapping (pinned by tests)

| Local event | Existing gate call | Existing Host outcome exercised |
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
3. The Python host mirror is **not** the Host and proves no admission/admission
   receipt beyond these pinned rules. The Rust probe covers `VoiceGate` and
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
- Upstream Rust evidence on this worktree: `cargo test --lib
  --test voice_control -- --test-threads=1` → **25 passed**, including
  `voice_final_new_rejected_by_queue_full_or_no_fire_never_marks_closure`
  and `voice_pending_queue_merges_partials_once_and_enforces_bounds_and_dedupe`.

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
- Any CUDA import/load/inference failure raises `AsrUnavailable` with
  `cuda_runtime_unavailable` / `cuda_inference_failed`; there is no `except:
  device="cpu"` anywhere. CPU `faster-whisper` is a separate explicit
  `device="cpu"` construction. `SherpaOnlineBackend(device="cuda")` raises
  `AsrUnavailable("gpu_backend_unavailable")` because the installed wheel is
  CPU-only.
- CTranslate2 on Windows needed CUDA 12 `cublas64_12.dll`/`cudnn64_9.dll`:
  we pass the existing PyTorch `.../torch/lib` directory via
  `--cuda-libs-dir` (or `HR_AUDIO_CUDA_LIBS_DIR`), which prepends PATH and
  adds a DLL directory before importing CTranslate2. Without it, the run fails
  `cuda_runtime_unavailable` (no CPU fallback). Torch itself was not installed
  into the cache venv.
- faster-whisper 1.2.1 with PyAV 19.1.0 raises `TypeError: open() got an
  unexpected keyword argument 'metadata_errors'` when given a WAV path. We
  always decode WAV ourselves and pass a float32 mono numpy array to
  `transcribe()`, avoiding that path; no PyAV pin workaround is needed.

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
Runtime: Python 3.14.4, Windows 11 10.0.26200, RTX 4060 Laptop 8,188 MiB,
driver 610.62.

## Real inference evidence (committed under evidence/)

All four GPU runs were explicit `--device cuda --gpu-budget-mib 3072` with
`faster-whisper tiny float16`, Silero VAD, chunk 100 ms, partial interval
300 ms, partial minimum 500 ms, admission closed (simulated full lane) and
then opened once after final to admit the merged text, unless noted. Wall times
are unpaced unless marked paced: 3.5–7.4 s of WAV processed in well under a
second; the paced run processed 3.535 s in 3.501 s wall.

| Evidence file | Input -> final recognized text | Events / acks | Latency (ms, partial count / p50 / p95 / max; final) | Load ms | VRAM delta load / peak (MiB, whole-GPU) | RSS MiB |
| --- | --- | --- | --- | --- | --- | --- |
| [gpu-faster-whisper-tiny-sapi-en-merge.json](evidence/gpu-faster-whisper-tiny-sapi-en-merge.json) | en TTS 3.535 s → `Please open the settings and check the network status.` | 7 partials + final; Queued→Updated×6→Finalized; dispatched round text = final | 8 / 53.392 / 301.534 / 301.534; final 70.514 | 1645.689 | +177 / 216 | 778.34 |
| [gpu-faster-whisper-tiny-sapi-en-paced-merge.json](evidence/gpu-faster-whisper-tiny-sapi-en-paced-merge.json) | same WAV, paced real-time replay 3.501 s wall | same; p50 28.863, p95/max 233.567; final 47.061 | 8 / 28.863 / 233.567 / 233.567; final 47.061 | 7162.025 | +179 / 229 | 778.01 |
| [gpu-faster-whisper-tiny-sapi-zh-merge.json](evidence/gpu-faster-whisper-tiny-sapi-zh-merge.json) | zh TTS 4.76 s, two VAD segments → `請幫我打開設置`, `然後查看網絡狀態` (tiny outputs Traditional script; semantic match) | 9 partials + 2 finals; each Queued→Updated…→Finalized; two rounds admitted with final texts | 11 / 29.351 / 371.452 / 371.452; final 2, mean 60.676, p50 48.485, max 72.866 | 3664.217 | +186 / 236 | 779.72 |
| [gpu-faster-whisper-tiny-two-turn-barge-redirect.json](evidence/gpu-faster-whisper-tiny-two-turn-barge-redirect.json) | synthetic two-turn en 7.36 s, admission open, `--barge-in redirect` → finals correct: `Please open the settings and check the network status.` and `Please turn off the Bluetooth adapter.` | partial 1001#1 `Accepted` round1; later Duplicate; at second speech onset `Redirected` supersedes [1001], cancelled_rounds [1]; partial 1002#1 `Accepted` round2; later Duplicate | 14 / 32.240 / 398.526 / 398.526; final 2, mean 50.314, p50 44.354, max 56.275 | 2516.561 | +179 / 229 | 780.9 |
| [gpu-faster-whisper-tiny-two-turn-barge-stop.json](evidence/gpu-faster-whisper-tiny-two-turn-barge-stop.json) | same two-turn WAV, admission open, `--barge-in stop` | partial 1001#1 `Accepted` round1; at second speech onset `Stopped` reason `voice_stop`; one estop; all new-utterance partials/final `Rejected(estopped)`; only one dispatched request | 14 / 29.075 / 261.758 / 261.758; final 2, mean 49.544, p50 32.724, max 66.363 | 1946.925 | +179 / 229 | 780.7 |
| [cpu-sherpa-zipformer-int8-sapi-en-merge.json](evidence/cpu-sherpa-zipformer-int8-sapi-en-merge.json) | en TTS 3.535 s, explicit sherpa int8 CPU → final `PLEASE OPEN THE SETTINGS AND CHECK THE NETWORK STATUS` (uppercase model style) | 8 partials + final; Queued→Updated×7→Finalized; merged round admitted with final text | 85 per-chunk decode ops / 0.051 / 6.831 / 22.268; final 7.072 | 894.158 | not applicable (explicit CPU) | 145.40 |

RSS includes interpreter + loaded model + worker (measured via psutil).
Whole-GPU VRAM delta is `nvidia-smi memory.used` after load minus before-load
baseline on the whole GPU; other GPU clients on this shared machine moved the
baseline between runs (1096–2475 MiB). Across runs load delta was 177–186 MiB
and observed peak 216–236 MiB in committed evidence (an earlier smoke run
observed 254/291); this is coarse shared-GPU signal, not per-process VRAM.
Budget refusal: `--gpu-budget-mib 64` refuses before load with
`budget_below_required` (required 512), verified by
`test_gpu_budget_refusal_is_typed_and_never_falls_back_to_cpu`; no model was
loaded and no CPU run happened. A CUDA-request failure path is implemented
(`AsrUnavailable(cuda_runtime_unavailable)`); the successful runs used
`--cuda-libs-dir` pointing at existing PyTorch CUDA 12 DLLs.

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

## Reproduce

Use an external cache (no secrets, no paid APIs; network only for the model
downloads listed above). Example commands from a shell with
`HR_LOCAL_AUDIO_CACHE` and `HR_AUDIO_CUDA_LIBS_DIR` set:

```sh
# unit tests (no models, no hardware required)
python -m pytest -q tools/local_audio/tests/test_events.py tools/local_audio/tests/test_gate.py \
  tools/local_audio/tests/test_audio.py tools/local_audio/tests/test_pipeline.py

# real-model evidence tests + Rust probe (optional; skip when env/files absent)
python -m pytest -q tools/local_audio/tests/test_real_models.py tools/local_audio/tests/test_rust_conformance.py

# GPU merge demo then post-finish admission (simulated full voice lane)
python -m local_audio run-wav "$HR_LOCAL_AUDIO_CACHE/audio/sapi-en-open-settings.wav" \
  --asr faster-whisper --device cuda --model tiny --gpu-budget-mib 3072 \
  --cache-dir "$HR_LOCAL_AUDIO_CACHE" --cuda-libs-dir "$HR_AUDIO_CUDA_LIBS_DIR" \
  --language en --chunk-ms 100 --partial-interval-ms 300 --partial-min-audio-ms 500 \
  --barge-in none --admission closed --summary-out out.json --jsonl-out out.jsonl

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

# microphone stats only (no raw audio saved); returns opened/error JSON
python -m local_audio probe-microphone --seconds 0.5
python -m local_audio probe-env
```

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
  --probe "$HR_LOCAL_AUDIO_CACHE/cargo-target/debug/examples/local_audio_voice_probe.exe" \
  --report "$HR_LOCAL_AUDIO_CACHE/rust-conformance.json"
CARGO_TARGET_DIR="$HR_LOCAL_AUDIO_CACHE/cargo-target" cargo test --quiet --locked --offline \
  --manifest-path kernel/Cargo.toml --test voice_control -- --test-threads=1
```

Observed: conformance `125 commands_sent, 18 gate_checks, 107 state_checks,
0 mismatches` ([evidence/rust-conformance.json](evidence/rust-conformance.json));
`voice_control`: `25 passed; 0 failed` in 1.47 s. Build warnings are
pre-existing in untouched kernel files; our example compiled clean.

## Handoff / next steps

- Beneficiary: HyperReactor voice front-end contributors needing a local
  VAD/ASR capture prototype that respects existing VoiceGate partial/final/
  Stop/Redirect semantics without touching wire/vision work.
- Must stay intact: Rust Host authority, live permission checks (revocation
  at admission), bounded pending queue, no-retroactive-final dedupe, only voice
  rounds cancelled by Redirect, deterministic local Stop; no repo model
  binaries/private audio; explicit device choice.
- Remaining risks: host mirror is a subset not an independent Host; live
  microphone ASR and loopback not measured; co-residency not measured; tiny
  short-segment quality; first-partial immediate admission means only pending
  partials actually merge; no integration with PR #201/#207 paths or a Rust
  worker that stages audio; barge-in is VAD-onset not echo-aware.
