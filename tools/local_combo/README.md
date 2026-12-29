# Local OCR + local audio co-residency & VRAM evidence (2026-12-29)

Independent, additive measurement tooling for the roadmap question: can a CUDA-only
local EasyOCR worker and a CUDA faster-whisper tiny audio worker stay resident
together on the 8 GB RTX 4060 Laptop GPU, serve real synthetic frames/WAVs
alternately and concurrently, stay well below the 5.5 GB whole-card VRAM target,
and refuse over-budget/degraded-CUDA configurations without falling back to CPU?

**Nothing under `tools/local_ocr` or `tools/local_audio` is modified.  No paid or
free cloud API is called.  No credential is read, used or stored.**  The full
write-up is [docs/checkpoints/2026-12-29-local-vram-co-residency.md](../../docs/checkpoints/2026-12-29-local-vram-co-residency.md).

## Result snapshot (canonical run == the committed raw evidence)

| Metric | Observed |
| --- | --- |
| Whole-card `nvidia-smi memory.used` peak | **1891 MiB** = 1.847 GiB (baseline median 1071 MiB; delta +820 MiB) |
| 5.5 GB target | **PASS**: 1891 ≤ 5632 MiB (5.5 GiB) and ≤ 5245.2 MiB (5.5 GB decimal) |
| Workers resident | EasyOCR 1.7.2 CUDA (budget 1024 MiB) + faster-whisper tiny float16 CUDA (budget 3072 MiB), Silero VAD CPU |
| Measured rounds | 50 paired rounds = 20 alternating + 30 concurrent (plus 1 warm-up pair); 100 measured requests |
| Success | OCR 50/50 (5/5 ground-truth lines each, 250/250 chars exact); ASR 50/50 final text exact |
| OCR client latency (excl. warm-up) | P50 225.067 / P95 250.855 / P99 264.282 ms, max 264.282 |
| ASR client latency (excl. warm-up) | P50 604.304 / P95 664.162 / P99 692.286 ms, max 692.286 |
| Real overlap | 30/30 concurrent pairs had overlap > 0 (overlap P50 230.576 ms) |
| RSS / CPU (external psutil) | OCR max RSS 1281.49 MiB, 291.6 % of one core across its window; ASR max RSS 1045.17 MiB, 58.5 % |
| Budget / CUDA refusal | 6/6 real worker starts refused typed, non-zero exit, no ready event, no success result, no CPU fallback observed |
| Pure-cloud VLM comparison | token estimate only: **NOT TESTED** for latency/success/billing; no API call made |

Raw data: [`evidence/co-residency-2026-12-29.json`](evidence/co-residency-2026-12-29.json),
[`requests-2026-12-29.csv`](evidence/requests-2026-12-29.csv),
[`samples-2026-12-29.csv`](evidence/samples-2026-12-29.csv),
[`refusals-2026-12-29.json`](evidence/refusals-2026-12-29.json),
[`token-estimate-2026-12-29.json`](evidence/token-estimate-2026-12-29.json),
[`upstream-serve-jsonl-two-transcribes-2026-12-29.json`](evidence/upstream-serve-jsonl-two-transcribes-2026-12-29.json),
[`upstream-encoding-raw-glyph-n8.json`](evidence/upstream-encoding-raw-glyph-n8.json).

## Files

| File | Role |
| --- | --- |
| `combo_bench.py residency` | Spawns both real workers, keeps them resident, runs warm-up + alternating + concurrent rounds, samples nvidia-smi and per-worker psutil RSS/CPU, writes JSON + two CSVs with the summary block. |
| `combo_bench.py refusals` | Launches real worker processes for the low/high/missing GPU-budget and hidden-CUDA cases (ASR uses the unmodified upstream `-m local_audio serve-jsonl`; OCR uses unmodified `tools/local_ocr/ocr_worker.py`), records typed errors, exit codes, elapsed and GPU before/after. |
| `asr_resident_driver.py` | Additive JSONL driver for co-residency: one loaded upstream `FasterWhisperBackend`, fresh upstream `LocalAudioWorker` + `SileroVad` per transcribe. Workaround for the upstream pre-fix one-transcribe limit (below). Runs with the audio venv Python. |
| `upstream_serve_jsonl_probe.py` | Reproduces the raw upstream counterexample: two consecutive `transcribe` ops through unmodified `python -m local_audio serve-jsonl`. |
| `token_estimate.py` | Offline token arithmetic only: measured local structured outputs vs pure-cloud VLM image+prompt input scale using `docs/BUDGET.md` formulas. Calls no API. |
| `run_all.ps1` | Optional PowerShell wrapper: residency → upstream probe → refusals → token estimate. All paths come from env vars. |
| `evidence/` | Committed sanitized raw results (no captures, no raw audio, no keys, no home paths). |

## Environment (paths are env/args, never hardcoded usernames)

Required:

```powershell
$env:HR_LOCAL_AUDIO_CACHE  = '<external cache root: audio/, models/, venv/>'
$env:HR_AUDIO_CUDA_LIBS_DIR = '<directory containing CUDA 12 cuBLAS/cuDNN DLLs, e.g. torch/lib>'
# optional overrides:
# $env:HR_LOCAL_OCR_MODEL_DIR = '<EasyOCR model dir>'   # default ~/.EasyOCR/model
# $env:HR_OCR_PYTHON          = '<Python with CUDA torch + EasyOCR + PIL + psutil>' # default: python
# $env:HR_AUDIO_PYTHON        = '<audio venv python>'   # default: <cache>/venv/Scripts/python.exe (Windows) or venv/bin/python
```

The harness itself was run with the system Python 3.14.4 (`psutil`, Pillow present).
The audio worker runs with `<cache>/venv/Scripts/python.exe` (Python 3.14.4,
faster-whisper 1.2.1, ctranslate2 4.9.5, numpy 2.6.0, sherpa-onnx 2.0.4). The OCR
worker runs with system `python` (torch 2.14.0.dev20260613+cu126, CUDA runtime
12.6, EasyOCR 1.7.2, quantized cached CRAFT + zh_sim_g2 models). The default WAV
is `<cache>/audio/sapi-en-open-settings.wav`; override with `--wav`.

All model files live in the external caches; no model binary, raw screenshot,
raw WAV, key or account data is committed here. The OCR fixture is rendered in
memory by `tools/local_ocr/make_fixture.py` (the input section records its RGBA
SHA-256); the WAV is identified by its SHA-256 and WAV metadata only.

## Reproduce

From the repository root (PowerShell; set the two env vars above first):

```powershell
# 1. full co-residency measurement: 20 alternating + 30 concurrent paired rounds
python tools/local_combo/combo_bench.py residency --alt-rounds 20 --conc-rounds 30 --warmup 1 --tag 2026-12-29

# 2. raw upstream serve-jsonl two-transcribe counterexample (optional but in evidence)
python tools/local_combo/upstream_serve_jsonl_probe.py --tag 2026-12-29

# 3. real GPU budget / hidden-CUDA refusal cases
python tools/local_combo/combo_bench.py refusals --tag 2026-12-29

# 4. offline token-scale estimate (no network; reads the files above)
python tools/local_combo/token_estimate.py --tag 2026-12-29
```

`.\tools\local_combo\run_all.ps1` runs the same sequence. Smaller smoke runs:
`--alt-rounds 2 --conc-rounds 2 --out-dir $env:TEMPcombo-pilot --tag pilot`
(out-of-repo out-dir is labelled `<OUT_DIR>/...` in stdout; evidence scrubbing still applies).

Outputs (all overwritten on a re-run with the same tag; keep an archive if you need history):

- `evidence/co-residency-<tag>.json` — full raw record: config, input hashes, workers' ready/self-reported stats, markers, warm-ups, every measured request's full response, 297 sampler rows, final stats, summary.
- `evidence/requests-<tag>.csv` — one flat row per request: phase/round/worker/request id, success, client/worker latency, echo/accuracy/region/final fields, timestamps, OCR allocator memory.
- `evidence/samples-<tag>.csv` — one row per ~200 ms sampler tick: stage, nvidia-smi used/free/util, OCR & ASR rss/cpu/threads (Python process tree).
- `evidence/refusals-<tag>.json` — six real refusal cases, commands, exit codes, elapsed, typed JSON, GPU before/after, pass/fail.
- `evidence/token-estimate-<tag>.json` and `evidence/token-estimate-<tag>.csv` — formula checks, per-request local token rows, aggregate mins/medians/p95s, per-scenario cloud estimates.
- `evidence/upstream-serve-jsonl-two-transcribes-<tag>.json` — raw stdout responses for the pre-fix upstream counterexample.
- `evidence/upstream-encoding-raw-glyph-n8.json` — read-only snapshot of the two upstream media-bench encoding rows (raw/glyph N=8, 1280×720) with source CSV SHA-256; snapshot taken from the media-bench worktree before it was merged here, with source CSV SHA-256 recorded; used only to anchor cloud-side image dimensions.

## Measurement definitions

- **Phases.** 1 warm-up pair is executed first and excluded from latency/success aggregates but kept in `warmups` and in worker memory maxima. Then 20 alternating pairs: round 1 orders OCR→ASR, round 2 ASR→OCR, etc. Then 30 concurrent pairs: two threads wait on a shared barrier, then each calls its own worker; both workers are strictly one in-flight request per protocol. Overlap is `max(0, min(recv_ocr, recv_asr) − max(sent_ocr, sent_asr))` from monotonic timestamps.
- **Latency.** `client_latency_ms` = wall clock from just before writing the JSON line to just after the response line is parsed (includes pipe/JSON, OCR base64 decode, and for ASR this driver's per-request upstream VAD/pipeline setup). `worker_latency_ms` (OCR) = response `.latency_ms` around EasyOCR inference. `worker_wall_ms` (ASR) = `run_wav` wall (chunking + VAD + partials + final decode); `asr_final_decode_ms` = last final decode latency from worker stats. Percentiles use nearest-rank `ceil(q*n)-1`.
- **Success.** OCR: response `status==ok`, request_id/generation/expires_at_ms echoed, all 5 synthetic ground-truth lines found exactly, ≤256 regions. ASR: `event==transcribe_result`, ≥1 final, normalized final text exactly equals `Please open the settings and check the network status.` after lowercasing/punctuation removal. Raw texts and all finals are kept in the JSON for independent re-scoring.
- **VRAM.** Whole-GPU `nvidia-smi --query-gpu=memory.used,memory.free,utilization.gpu,memory.total --format=csv,noheader,nounits` at ~200 ms target from a sampler thread, plus direct snapshots at named stages. This includes non-benchmark desktop GPU clients (~1.07 GiB here) and is a shared-GPU signal, not per-process accounting. `vram_target_pass_*` checks the whole-card peak against 5.5 GiB (5632 MiB) and 5.5 GB decimal (5245.2 MiB).
- **Process memory/CPU.** psutil on the spawned PID's Python process tree (on Windows a venv `python.exe` launcher can be the parent of the real interpreter; `nvidia-smi`/conhost helper children are excluded). RSS includes interpreter + model; CPU is user+system seconds over the sample window and is also reported as % of one logical core (can exceed 100 % due to threads). ASR additionally reports its own in-process `stats().process` and `stats().vram` snapshots.
- **ASR worker self-report caveat.** Its `vram.delta_*` is whole-GPU `nvidia-smi` used delta relative to its own before-load baseline (taken while OCR was already resident); it is not per-process GPU memory. OCR self-report is the torch caching allocator's allocated/reserved/peak values after each inference.
- **Sanitisation.** Evidence strings pass through a scrubber that replaces cache, CUDA-lib, OCR model, WAV, repo and home paths with `<HR_...>`/`~` placeholders; the harness asserts no home directory or `X:\Users\...` path is present. No raw screenshots/audio are stored.

## Upstream `serve-jsonl` one-shot limitation and current fix status

At measurement time this branch (`dsh/vram-co-residency`, base merge `cf70b536`) contains
the upstream `617c1892` local-audio prototype. Its original `serve-jsonl` builds one
`LocalAudioWorker` and runs `run_wav()` on it; `run_wav()` ends in `worker.finish()` →
`LocalAudioPipeline.flush()` → sets `_closed = True` and flushes the VAD. A second
`transcribe` therefore returns `{"event":"error","code":"PipelineClosedError"}`.
Raw counterexample: `evidence/upstream-serve-jsonl-two-transcribes-2026-12-29.json`
(first transcribe succeeds 560.505 ms, second is `PipelineClosedError`, process exit 0).

Task constraint: do not change upstream semantics. So co-residency uses
`asr_resident_driver.py`: it imports the upstream classes unchanged, loads one
`FasterWhisperBackend` (the CUDA model) **once and keeps it resident**, and wraps that
backend in a fresh upstream `LocalAudioWorker` + `SileroVad` per transcribe request —
exactly the per-request pipeline/VAD isolation the fixed upstream does. Request/response
fields are the upstream JSONL fields; `transcribe_result` also carries a `driver` marker
and the ready/transcribe `stats` come from the last session's worker (backend-level
cumulative latency/vram/process are shared).

Fix status: audio-impl committed **`178e43d9`** on `dsh/local-audio-stream`
("Fix serve-jsonl to reuse resident ASR backend across requests") after this measurement:
it builds one backend and a fresh VAD/pipeline/queue/bridge/host mirror per `transcribe`,
keeps `run-wav` one-shot, and adds deterministic + real CPU sherpa CLI regression tests.
It was **not merged into the measured branch at data-capture time**; lead planned to merge
and re-run. Refusal tests already use the unmodified upstream `-m local_audio serve-jsonl`
CLI (they fail before any transcribe, so the one-shot limitation does not affect them).

## Limits (read before quoting numbers)

- Cloud columns are **estimates only**. No paid API, key, account or network call was used; cloud latency, success rate, accuracy and billing are **NOT TESTED**.
- Shared GPU/CPU: desktop GPU clients (~1.07 GiB) and other jobs move the baseline/latency; the numbers are one canonical run, not a service-level guarantee. During uncommitted trial runs, host load visibly changed startup/latency/peak; the committed evidence is the final clean run.
- One synthetic 960×540 UI frame and one 3.535 s synthetic English SAPI WAV, unpaced; no real screen capture, microphone, long soak, leak test, multi-request batching, barge-in or cancellation under co-residency.
- Workers are driven directly over their documented JSONL protocols; no Rust Host/Trigger admission, expiry, revocation or cloud-fallback path is involved in this measurement.
- The cloud token comparison uses the repository planning formula (deepseek-flash preset) and placeholder prompts; actual provider tokenizers/scaling/caching and output tokens are outside the estimate. Low-detail image estimates can be as small as local structured text, so the saving is not universal.
