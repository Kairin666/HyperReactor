# Local OCR + local audio co-residency & VRAM evidence (2026-12-29)

Independent, additive measurement tooling for the roadmap question: can a CUDA-only
local EasyOCR worker and a CUDA faster-whisper tiny audio worker stay resident
together on the 8 GB RTX 4060 Laptop GPU, serve real synthetic frames/WAVs
alternately and concurrently, stay well below the 5.5 GB whole-card VRAM target,
and refuse over-budget/degraded-CUDA configurations without falling back to CPU?

**No paid or free cloud API is called. No credential is read, used or stored.**
The additive tools do not modify OCR or audio worker semantics. The branch now
also contains the upstream fix `178e43d9` (merged as `f37725f7`); see the branch
history and post-fix verification below. Full write-up:
[docs/checkpoints/2026-12-29-local-vram-co-residency.md](../../docs/checkpoints/2026-12-29-local-vram-co-residency.md).

## Branch history

- **Canonical 50-round dataset** — measured on base merge `cf70b536` (audio `617c1892`, before the fix). The old upstream `serve-jsonl` closed its pipeline after one transcribe, so this run used the additive `asr_resident_driver.py` (one resident upstream backend + fresh upstream VAD/pipeline per request). All original evidence files keep their original names and bytes.
- **Fix merged** — `178e43d9` ("Fix serve-jsonl to reuse resident ASR backend across requests") from `dsh/local-audio-stream` was merged into `dsh/vram-co-residency` as merge commit `f37725f7`. The final branch contains the fixed unmodified upstream CLI; no upstream semantics were changed by this task.
- **Post-fix verification** — the real fixed `python -m local_audio serve-jsonl` with two consecutive transcribes succeeds both times from one PID/one loaded backend, and its final payloads/acks match the driver. A small residency re-run (5 alternating + 5 concurrent pairs + 1 warm-up) on the fixed CLI confirms the VRAM conclusion.

## Result snapshot

### Canonical 50-round run (pre-fix `617c1892` + additive driver)

| Metric | Observed |
| --- | --- |
| Whole-card `nvidia-smi memory.used` sampled peak | **1891 MiB** = 1.847 GiB (baseline median 1071 MiB; delta +820 MiB); ~200 ms grid, observed maximum |
| 5.5 GB target | **PASS**: 1891 ≤ 5632 MiB (5.5 GiB) and ≤ 5245.2 MiB (5.5 GB decimal) |
| Workers resident | EasyOCR 1.7.2 CUDA (budget 1024 MiB) + faster-whisper tiny float16 CUDA (budget 3072 MiB), Silero VAD CPU |
| Measured rounds | 50 paired rounds = 20 alternating + 30 concurrent (plus 1 warm-up pair); 100 measured requests |
| Success | OCR 50/50 (5/5 ground-truth lines each, 250/250 lines exact); ASR 50/50 final text exact |
| OCR client latency (excl. warm-up) | P50 225.067 / P95 250.855 / P99 264.282 ms, max 264.282 |
| ASR client latency (excl. warm-up) | P50 604.304 / P95 664.162 / P99 692.286 ms, max 692.286 |
| Real overlap | 30/30 concurrent pairs had overlap > 0 (overlap P50 230.576 ms) |
| RSS / CPU (external psutil) | OCR max RSS 1281.49 MiB, 291.6 % of one core across its window; ASR max RSS 1045.17 MiB, 58.5 % |
| Budget / CUDA refusal (pre-fix) | 6/6 real worker starts refused typed, non-zero exit, no ready event, no success result, no CPU fallback observed |
| Pure-cloud VLM comparison | token estimate only: **NOT TESTED** for latency/success/billing; no API call made |

Raw: [`co-residency-2026-12-29.json`](evidence/co-residency-2026-12-29.json),
[`requests-2026-12-29.csv`](evidence/requests-2026-12-29.csv),
[`samples-2026-12-29.csv`](evidence/samples-2026-12-29.csv),
[`refusals-2026-12-29.json`](evidence/refusals-2026-12-29.json),
[`token-estimate-2026-12-29.json`](evidence/token-estimate-2026-12-29.json),
[`upstream-encoding-raw-glyph-n8.json`](evidence/upstream-encoding-raw-glyph-n8.json).

### Post-fix verification (`178e43d9` merged, unmodified upstream `serve-jsonl`)

Real audio venv, real CUDA faster-whisper tiny, one worker subprocess per session, two consecutive `transcribe` ops (+ `stats`, `shutdown`). Evidence: [`serve-jsonl-fixed-verification-2026-12-29.json`](evidence/serve-jsonl-fixed-verification-2026-12-29.json) (all 18 checks true).

| Session | Events | Wall ms (2 transcribes) | PID(s) across stats | `load_ms` values | `latency_ms.final.count` after each transcribe |
| --- | --- | --- | --- | --- | --- |
| pre-fix `617c1892` (saved counterexample) | ready, transcribe_result, **error PipelineClosedError**, bye | [560.505] | — | — | — |
| **fixed upstream `serve-jsonl`** | ready, **transcribe_result, transcribe_result**, stats, bye | **1094.720 / 322.370** | `[33484]` | `[2284.768]` | `[1, 2]` |
| additive driver (fresh check) | ready, transcribe_result, transcribe_result, stats, bye | 551.045 / 344.698 | `[44892]` | `[9192.762]` | `[1, 2]` |

Fixed CLI: both finals are the expected sentence, no errors, exit 0; same PID for ready + both transcripts + stats, one load_ms value, cumulative final count 1→2, and no `driver` marker (proves the real upstream path, not the workaround). Fixed vs driver: final payloads (text/utterance_id/revision), event counts and acks are identical; both have same load_ms/pid within their session. Old counterexample: exactly one transcribe_result then `PipelineClosedError`.

Post-fix small residency — **exploratory smoke only**: 5 alternating + 5 concurrent pairs = **n=10 measured requests per worker**, not to be merged with the canonical n=50 dataset and not an SLA. Command: `python tools/local_combo/combo_bench.py residency --asr-transport upstream --alt-rounds 5 --conc-rounds 5 --warmup 1 --tag post-fix-2026-12-29`. Evidence: [`co-residency-post-fix-2026-12-29.json`](evidence/co-residency-post-fix-2026-12-29.json), [`requests-post-fix-2026-12-29.csv`](evidence/requests-post-fix-2026-12-29.csv), [`samples-post-fix-2026-12-29.csv`](evidence/samples-post-fix-2026-12-29.csv).

| Metric | Post-fix fixed-upstream run |
| --- | --- |
| Rounds / success | 10 paired rounds (5 alternating + 5 concurrent) + 1 warm-up; 10/10 OCR and 10/10 ASR measured requests succeeded |
| Whole-card VRAM (sampled) | baseline 1063 → OCR idle 1310 → ASR idle 1488 → **sampled peak 1866 MiB** (1.822 GiB, Δ+803; raw free min 6090) → final idle 1834 → after shutdown 1063; **PASS** both 5.5 GiB and 5.5 GB decimal (observed max; 123 rows) |
| Self-report | OCR peak allocated 400.99 / reserved 436.0 MiB (budget 1024); ASR delta load 178, delta peak 524, final used 1834 (budget 3072) |
| Latency (ms, measured only) | OCR client P50 195.888 / P95 227.939 / P99 227.939; ASR client P50 499.704 / P95 609.611 / P99 609.611; ASR `worker_wall` P50 354.267; final decode P50 34.832 |
| Alternating vs concurrent P50 (ms) | OCR 177.209 vs 222.725; ASR 463.012 vs 573.102; 5/5 concurrent pairs overlapped (P50 222.733 ms); warm-up OCR 419.753 / ASR 710.307 |
| Backend reuse across all 10 measured ASR requests | one PID `40320`, one `load_ms` value `4864.804`, `latency_ms.final.count` 2..11 (warm-up was 1); exit 0 both workers |
| RSS/CPU (short window, includes load) | OCR peak RSS 1285.65 MiB, 40.563 s CPU = 176.0 % of one core; ASR peak RSS 884.16 MiB, window delta 5.843 s CPU = 38.2 %; ASR self final 880.3 MiB / 5.843 s / 36 threads. The ASR self CPU is cumulative `cpu_times` since worker creation and numerically equals the external window delta here; external last-sample cumulative was 5.906 s (first sample 0.063 s). |

**Small-sample boundary:** this post-fix table is an exploratory smoke run with n=10 measured requests per worker (5 alternating + 5 concurrent pairs, plus 1 warm-up pair). Percentiles here (e.g. P95/P99) are descriptive only and often coincide with the maximum; do not merge these rows with the canonical n=50 distribution or quote them as an independent SLA. The back-end reuse facts (one PID, one load_ms, cumulative final count) are direct correctness evidence, not a latency estimate.

Post-fix refusal rerun (`refusals --tag post-fix-2026-12-29`): **6/6 pass**, same typed codes and non-zero exit codes, no ready/success result, `cpu_fallback_observed=false`; see [`refusals-post-fix-2026-12-29.json`](evidence/refusals-post-fix-2026-12-29.json). GPU used before→after was **not unchanged in all cases**: `asr_gpu_budget_omitted` 1063→1071 (+8 MiB) and `asr_hidden_cuda` 1071→1063 (−8 MiB), the other four 1063→1063; this ±8 MiB is desktop-client fluctuation on the shared GPU. Only the canonical pre-fix capture had all six at 1063→1063; elapsed times also differ.

## Files

| File | Role |
| --- | --- |
| `combo_bench.py residency` | Spawns both real workers, keeps them resident, runs warm-up + alternating + concurrent rounds, samples nvidia-smi and per-worker psutil RSS/CPU, writes JSON + two CSVs with the summary block. `--asr-transport upstream` (default now) = fixed unmodified `python -m local_audio serve-jsonl`; `--asr-transport driver` = pre-fix additive driver used for the canonical 50-round run. |
| `combo_bench.py refusals` | Launches real worker processes for the low/high/missing GPU-budget and hidden-CUDA cases (ASR uses the unmodified upstream `-m local_audio serve-jsonl`; OCR uses unmodified `tools/local_ocr/ocr_worker.py`), records typed errors, exit codes, elapsed and GPU before/after. |
| `post_fix_verify.py` | Launches fixed upstream `serve-jsonl` and the driver with two consecutive transcribes each; compares finals/event counts/acks/PID/load_ms/final.count and the saved pre-fix counterexample; writes `serve-jsonl-fixed-verification-<tag>.json`. |
| `asr_resident_driver.py` | Additive JSONL driver kept for the pre-fix canonical run/comparison: one loaded upstream `FasterWhisperBackend`, fresh upstream `LocalAudioWorker` + `SileroVad` per transcribe. Runs with the audio venv Python. |
| `upstream_serve_jsonl_probe.py` | Raw two-consecutive-transcribe probe of the checked-out upstream CLI. Default output now `upstream-serve-jsonl-two-transcribes-repro-<tag>.json` (on the fixed branch both succeed); the historical pre-fix counterexample file is never overwritten unless `--output-name` points at it. |
| `token_estimate.py` | Offline token arithmetic only: measured local structured outputs vs pure-cloud VLM image+prompt input scale using `docs/BUDGET.md` formulas. Calls no API. |
| `run_all.ps1` | Optional PowerShell wrapper: residency (default fixed upstream; `-AsrTransport driver` for pre-fix reproduction) → `post_fix_verify.py` → refusals → token estimate. All paths come from env vars. |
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
# Current branch default is the fixed upstream serve-jsonl (--asr-transport upstream).
# Fresh tag avoids overwriting the committed canonical files:
python tools/local_combo/combo_bench.py residency --asr-transport upstream --alt-rounds 20 --conc-rounds 30 --warmup 1 --tag repro-2026-12-29

# Post-fix verification vs driver vs old counterexample (fixed CLI is real CUDA):
python tools/local_combo/post_fix_verify.py --tag 2026-12-29

# Real GPU budget / hidden-CUDA refusal cases (upstream CLI):
python tools/local_combo/combo_bench.py refusals --tag 2026-12-29

# Offline token-scale estimate (no network; reads canonical co-residency evidence):
python tools/local_combo/token_estimate.py --tag 2026-12-29

# Reproduce the original pre-fix canonical run (617c1892 + additive driver), e.g. with a new tag:
python tools/local_combo/combo_bench.py residency --asr-transport driver --alt-rounds 20 --conc-rounds 30 --warmup 1 --tag prefix-repro-2026-12-29
```

`tools/local_combo/run_all.ps1` runs residency (fixed upstream by default; `-AsrTransport driver` for pre-fix) → `post_fix_verify.py` → refusals → token estimate. Smaller smoke run: `--alt-rounds 2 --conc-rounds 2 --out-dir "$env:TEMP\combo-pilot" --tag pilot` (out-of-repo out-dir is labelled `<OUT_DIR>/...` in stdout; evidence scrubbing still applies).

Outputs (all overwritten on a re-run with the same tag; use a fresh tag to keep the canonical files):

- `evidence/co-residency-<tag>.json` — full raw record: config (incl. `asr_transport` on newer runs), input hashes, workers' ready/self-reported stats, markers, warm-ups, every measured request's full response, sampler rows, final stats, summary.
- `evidence/requests-<tag>.csv` — one flat row per request: phase/round/worker/request id, success, client/worker latency, echo/accuracy/region/final fields, timestamps, OCR allocator memory.
- `evidence/samples-<tag>.csv` — one row per ~200 ms sampler tick: stage, nvidia-smi used/free/util, OCR & ASR rss/cpu/threads (Python process tree).
- `evidence/refusals-<tag>.json` — six real refusal cases, commands, exit codes, elapsed, typed JSON, GPU before/after, pass/fail.
- `evidence/token-estimate-<tag>.json` and `evidence/token-estimate-<tag>.csv` — formula checks, per-request local token rows, aggregate mins/medians/p95s, per-scenario cloud estimates.
- `evidence/serve-jsonl-fixed-verification-<tag>.json` — fixed upstream vs driver vs pre-fix raw responses, PID/load_ms/final.count evidence and checks.
- `evidence/co-residency-post-fix-2026-12-29.*` and `refusals-post-fix-2026-12-29.json` — small post-fix fixed-upstream residency and refusal rerun.
- `evidence/upstream-serve-jsonl-two-transcribes-2026-12-29.json` — **pre-fix 617c1892** raw counterexample (one transcribe_result then PipelineClosedError); current-branch probe writes `upstream-serve-jsonl-two-transcribes-repro-<tag>.json` instead.
- `evidence/upstream-encoding-raw-glyph-n8.json` — read-only snapshot of the two upstream media-bench encoding rows (raw/glyph N=8, 1280×720) with source CSV SHA-256; used only to anchor cloud-side image dimensions.

## Measurement definitions

- **Phases.** 1 warm-up pair is executed first and excluded from latency/success aggregates but kept in `warmups` and in worker memory maxima. Then alternating pairs (round 1 OCR→ASR, round 2 ASR→OCR, …), then concurrent pairs where two threads wait on a shared barrier and each calls its own worker. Each worker is strictly one in-flight request per protocol. Overlap is `max(0, min(recv_ocr, recv_asr) − max(sent_ocr, sent_asr))` from monotonic timestamps. Canonical: 20 alternating + 30 concurrent. Post-fix small rerun: 5 + 5.
- **Latency.** `client_latency_ms` = wall clock from just before writing the JSON line to just after the response line is parsed (includes pipe/JSON, OCR base64 decode, and for ASR the per-request upstream VAD/pipeline/session setup). `worker_latency_ms` (OCR) = response `.latency_ms` around EasyOCR inference. `worker_wall_ms` (ASR) = `run_wav` wall (chunking + VAD + partials + final decode; excludes VAD/session construction); `asr_final_decode_ms` = last final decode latency from worker stats. Percentiles use nearest-rank `ceil(q*n)-1`.
- **Success.** OCR: response `status==ok`, request_id/generation/expires_at_ms echoed, all 5 synthetic ground-truth lines found exactly, ≤256 regions. ASR: `event==transcribe_result`, ≥1 final, normalized final text exactly equals `Please open the settings and check the network status.` after lowercasing/punctuation removal. Raw texts and all finals are kept in the JSON for independent re-scoring.
- **VRAM (sampled).** Whole-GPU `nvidia-smi --query-gpu=memory.used,memory.free,utilization.gpu,memory.total --format=csv,noheader,nounits` at ~200 ms target from a sampler thread, plus direct snapshots at named stages. This includes non-benchmark desktop GPU clients (~1.05–1.07 GiB here) and is a shared-GPU signal, not per-process accounting. `vram_target_pass_*` checks the whole-card sampled peak against 5.5 GiB (5632 MiB) and 5.5 GB decimal (5245.2 MiB).
  - **Sampling alignment/lag:** each row reads `mono_ms` and `stage` *before* invoking nvidia-smi; `utc` and psutil fields are read *after* it returns (~52.6–105.1 ms later in the canonical run; median 56.1 ms), and the GPU value comes from within that call. Canonical row start spacing was 200.64–221.686 ms (p50 204.195, p95 206.559). Boundary rows can carry the previous stage label while including a new process: the last baseline row (mono 1227.177 ms) already has OCR PID 16388 at 8.02 MiB RSS while GPU used is still 1071 MiB; the other six baseline rows have no OCR pid and the median stays 1071. `stage_summary` groups by the pre-query label.
  - **Peak is an observation, not an exact maximum:** canonical 1891 MiB appears only in one concurrent row at 55351.623 ms (neighbors 1859/1859; warm-up already reached 1884; alternating max 1874). A ~200 ms grid cannot exclude shorter spikes. Newer script rows also record `stage_at_query_end`, `gpu_query_done_mono_ms`, `gpu_query_latency_ms` and `utc_capture_lag_ms`; the canonical rows predate those fields.
  - **Two free-memory definitions:** `gpu_free_mib` is the raw nvidia-smi `memory.free` field; `used+free` can be 7957 MiB vs 8188 total (231–232 MiB reserved/unreported). Upstream ASR stats derive `vram.free_mib = total_mib - system_used_mib` (canonical ready 6682, final 6329), which is NOT the raw field (asr_loaded_idle 6451; final direct snapshot 6098). Never mix them; the target check uses `memory.used` only.
- **Process memory/CPU.** psutil on the spawned PID's Python process tree (on Windows a venv `python.exe` launcher can be the parent of the real interpreter; `nvidia-smi`/conhost helper children are excluded). RSS includes interpreter + model. CPU is psutil user+system seconds on the worker Python tree; two numbers must not be conflated: the **last-sample cumulative** is since process creation, while the **window delta** is last cumulative minus first cumulative. Average % uses the window delta divided by the first→last sample window (one logical core = 100 %, can exceed 100 % due to threads). Canonical OCR: first cumulative 0.000, last 125.828+45.172=171.0, window delta 171.0 → 291.6 % over 58.644 s. Canonical ASR: first cumulative 0.047+0.078=0.125, last 20.188+5.891=26.079, **window delta 25.954** → 58.5 % over 44.375 s. So 25.954 is not the sum of last-sample components. The canonical summary has `cpu_total_s_over_sample_window`; raw first/last rows let both values be recomputed, and newer runs also emit `cpu_total_s_first_sample_cumulative`, `cpu_total_s_last_sample_cumulative` and `cpu_total_definition`. ASR additionally reports its own in-process `stats().process` and `stats().vram` snapshots; its self-process CPU is also psutil `cpu_times` cumulative since worker creation (canonical 25.891 s), not a window delta.
- **ASR worker self-report caveat.** Its `vram.delta_*` is whole-GPU `nvidia-smi` used delta relative to its own before-load baseline (taken while OCR was already resident); it is not per-process GPU memory. Its `vram.free_mib` is derived by upstream as `total_mib - system_used_mib` (canonical ready 6682=8188−1506, final 6329=8188−1859; post-fix small run ready 6700, final 6354), not the raw nvidia-smi `memory.free` field (canonical asr_loaded_idle 6451; final direct snapshot 6098; raw used+free=7957 vs total 8188). OCR self-report is the torch caching allocator's allocated/reserved/peak values after each inference.
- **Sanitisation.** Evidence strings pass through a scrubber that replaces cache, CUDA-lib, OCR model, WAV, repo and home paths with `<HR_...>`/`~` placeholders; the harness asserts no home directory or `X:\Users\...` path is present. No raw screenshots/audio are stored.

## Upstream `serve-jsonl` one-shot limitation (pre-fix `617c1892`) and fix (`178e43d9`)

On the pre-fix branch (`cf70b536`, audio `617c1892`) the original `serve-jsonl` built one `LocalAudioWorker` and ran `run_wav()` on it. `run_wav()` ends in `worker.finish()` → `LocalAudioPipeline.flush()` → sets `_closed = True` and flushes the VAD, so a second `transcribe` returned `{"event":"error","code":"PipelineClosedError"}`. Raw counterexample: [`upstream-serve-jsonl-two-transcribes-2026-12-29.json`](evidence/upstream-serve-jsonl-two-transcribes-2026-12-29.json) (first transcribe succeeds 560.505 ms, second `PipelineClosedError`, process exit 0). The canonical 50-round co-residency run therefore used `asr_resident_driver.py`: imports upstream classes unchanged, loads one `FasterWhisperBackend` once and keeps it resident, and wraps it in a fresh upstream `LocalAudioWorker` + `SileroVad` per transcribe. Its `transcribe_result` carries a `driver` marker; ready/transcribe `stats` are backend-cumulative for latency/vram/process.

**Fix merged:** audio-impl committed **`178e43d9`** on `dsh/local-audio-stream` ("Fix serve-jsonl to reuse resident ASR backend across requests"): one backend plus a fresh VAD/pipeline/queue/bridge/host mirror per `transcribe`; `run-wav` stays one-shot; deterministic + real CPU sherpa CLI regression tests added. It is in this branch via merge commit `f37725f7`. Post-fix evidence: the real fixed CLI returns two `transcribe_result`s from one PID `33484`, one `load_ms` `2284.768`, cumulative final decode counts `[1,2]`, no errors; the driver returns the identical finals payloads/acks. Post-fix small residency continues to PASS the 5.5 GB target (peak 1866 MiB). `asr_resident_driver.py` is kept only for the pre-fix canonical run/comparison; the default residency transport is now the fixed upstream CLI.

## Limits (read before quoting numbers)

- Cloud columns are **estimates only**. No paid API, key, account or network call was used; cloud latency, success rate, accuracy and billing are **NOT TESTED**.
- Shared GPU/CPU: desktop GPU clients (~1.05–1.07 GiB) and other jobs move the baseline/latency; the numbers are one canonical run, not a service-level guarantee. During uncommitted trial runs, host load visibly changed startup/latency/peak; the committed evidence is the final clean run. The post-fix small run was on a quieter host and is not directly comparable latency-for-latency with the canonical run.
- **Peak precision and boundaries:** the whole-card peak is the maximum observed on a ~200 ms sampler grid, not an exact instantaneous maximum (shorter spikes cannot be excluded). Canonical 1891 MiB occurs in a single concurrent sample with neighbors at 1859; canonical baseline includes one boundary row that already contains the new OCR process while still measuring 1071 MiB used. Values for `nvidia-smi memory.free` and ASR-derived `total-used` free are different definitions — see Measurement definitions.
- **Post-fix scope:** the canonical 50-round dataset was captured before the fix with the driver; after merging `178e43d9` we directly verified fixed `serve-jsonl` two-transcribe reuse and reran only an exploratory 10-round smoke residency (5+5, n=10 measured requests per worker; plus post-fix refusals 6/6). Do not merge the post-fix smoke rows with canonical n=50 or quote its P95/P99 as an SLA. A full 50-round rerun on the fixed CLI is left to whoever wants tighter post-fix latency distributions; the VRAM conclusion is unchanged in the small run. Post-fix refusal GPU before→after differed by ±8 MiB in 2 cases from desktop-client fluctuation; only the canonical pre-fix six were all 1063→1063.
- One synthetic 960×540 UI frame and one 3.535 s synthetic English SAPI WAV, unpaced; no real screen capture, microphone, long soak, leak test, multi-request batching, barge-in or cancellation under co-residency.
- Workers are driven directly over their documented JSONL protocols; no Rust Host/Trigger admission, expiry, revocation or cloud-fallback path is involved in this measurement.
- The cloud token comparison uses the repository planning formula (deepseek-flash preset) and placeholder prompts; actual provider tokenizers/scaling/caching and output tokens are outside the estimate. Low-detail image estimates can be as small as local structured text, so the saving is not universal. The local side counts the OCR/ASR payload + 10-token text envelope without an instruction prompt; adding the same 31/34-token prompt to the local side shrinks the high-detail savings from 42.2 %/65.8 % to 33.5 %/60.2 % and makes local input larger than low-detail cloud input (see report §4.2).
