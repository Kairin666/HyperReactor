# Dynamic media encoding benchmark (task media-bench, 2026-12-29)

Reproducible measurement of the nine `media::encode` encodings on a deterministic,
synthetic dynamic-UI corpus.  It adds no production behaviour and changes no default:
the Rust files are `kernel/examples/bench_dynamic_media.rs` (single-image encoding),
`kernel/examples/bench_dynamic_media_request.rs` (request-level `max_images` follow-up) and
`kernel/examples/bench_dynamic_media_budget.rs` (max_bytes/max_tokens/pinned follow-up);
everything else here is measurement code, generated raw data or the report input tables.
The human report is
`docs/checkpoints/2026-12-29-dsh-dynamic-media.md`.

## One command from the repo root

```sh
python kernel/benchmarks/dynamic-media/run_dynamic_media.py --device cuda
```

The default work directory is `target/dynamic-media-bench` (gitignored; about 340 MB
of temporary RGBA frames plus one PPM per valid condition).  Tracked results and
figures go to `kernel/benchmarks/dynamic-media/results/` and
`docs/figures/dynamic-media/`.  The run is:

1. `synth_ui.py --out target/dynamic-media-bench/corpus` - deterministic Pillow UI
   frames, `manifest.json`, ground-truth tokens and glyph events.
2. `cargo run --offline --locked --manifest-path kernel/Cargo.toml --all-features
   --release --example bench_dynamic_media -j 4 -- --manifest ... --out
   kernel/benchmarks/dynamic-media/results/raw_measurements.json --emit
   target/dynamic-media-bench/ppm --counts 2,4,8,16 --repeats 5 --warmups 1
   --quality 90`
3. `python kernel/benchmarks/dynamic-media/ocr_eval.py --measurements ...
   --images target/dynamic-media-bench/ppm --out .../raw_ocr.json --device cuda`
4. `python kernel/benchmarks/dynamic-media/analyze.py --measurements ... --ocr ...
   --out-dir .../results --figures docs/figures/dynamic-media --images .../ppm`
5. `run_dynamic_media.py --environment-only` (also called by the full command).

`--device cpu` is an explicit opt-in; with the default `cuda` the OCR script exits when
torch CUDA is unavailable instead of falling back.  The scripts use only local files
and the cached EasyOCR models; they make no provider/API call and need no API key.

## Request-level max_images follow-up

```sh
python kernel/benchmarks/dynamic-media/run_request_budget.py
```

This second, independent one-command run reuses or creates the same corpus, runs
`--example bench_dynamic_media_request` through a real Host and an offline HTTP
`HttpBackend` Recorder, then runs `analyze_request.py` and the shared environment
collector.  It needs no OCR and makes no network call.  Use `--skip-synth --skip-build`
to reuse existing stages.  It writes `results/raw_request_budget.json`,
`results/summary_request_budget.csv`, `results/summary_request_budget_runs.csv`,
`results/report_tables_request.md`, and updates `environment.json`.  The report section
is 2.6.

## Budget-modes follow-up (`max_bytes`, `max_tokens`, `pinned`)

```sh
python kernel/benchmarks/dynamic-media/run_budget_modes.py
```

This third, independent one-command run reuses or creates the same corpus (`--skip-synth`
to reuse), runs `--example bench_dynamic_media_budget` through the real Host and offline
HTTP `HttpBackend` Recorder, then runs `analyze_budget_modes.py` and the environment
collector. No OCR/network/API call; the canonical `raw_request_budget.json` and
`raw_measurements.json` are never overwritten. It writes `results/raw_budget_modes.json`,
`results/summary_budget_modes.csv`, `results/summary_budget_modes_runs.csv` and
`results/report_tables_budget_modes.md`; the report section is 2.7. Use `--skip-build`
to reuse the compiled example and `--skip-analyze` to skip re-aggregation.

## Files

| file | purpose |
|---|---|
| `synth_ui.py` | Six 1280x720 scenes x 16 frames at 16 Hz (62.5 ms): `text_change`, `progress`, `pointer`, `scroll`, `multi_region`, `noise`.  Writes raw RGBA8 frames + `manifest.json` (timestamps, ground-truth tokens, events). |
| `ocr_eval.py` | Runs locally cached EasyOCR `Reader(['ch_sim','en'], gpu=True, download_enabled=False)` over the 198 emitted PPMs; stores raw boxes, confidence, bounding boxes, reading-order text.  OCR probe, not a VLM. |
| `analyze.py` | Recomputes summary CSVs, `report_tables.md` and 5 of the 6 figures from the two raw JSON files. The contact sheet also needs the same-run PPM directory passed via `--images` (runtime product, not committed). |
| `run_dynamic_media.py` | Orchestrator for the main run + shared `environment.json` collector. |
| `analyze_request.py` | Aggregates `raw_request_budget.json` into the two request CSVs and `report_tables_request.md`. |
| `run_request_budget.py` | One-command orchestrator for the request-level `max_images` follow-up (no OCR). |
| `analyze_budget_modes.py` | Aggregates `raw_budget_modes.json` into `summary_budget_modes.csv`, `summary_budget_modes_runs.csv` and `report_tables_budget_modes.md`; verifies thresholds are candidate suffix sums and checks delivered/dropped/degraded. |
| `run_budget_modes.py` | One-command orchestrator for the budget-modes follow-up (`max_bytes`/`max_tokens`/pinned/combinations; no OCR). |
| `results/raw_budget_modes.json` | Unmodified output of `bench_dynamic_media_budget`: meta (frozen candidate URL bytes + Host visual token costs), 32 conditions, 160 runs (5 measured + 1 warmup per condition). |
| `results/summary_budget_modes.csv` | One row per budget-mode condition: limits, delivered candidates/count, dropped, body bytes, degraded reasons, tokens and ages. |
| `results/summary_budget_modes_runs.csv` | One flat row per measured run (160), including per-image ages, delivered/pinned candidates and raw timestamps. |
| `results/report_tables_budget_modes.md` | Generated budget-mode tables quoted in report section 2.7. |
| `results/raw_request_budget.json` | Unmodified output of `bench_dynamic_media_request`: meta, 32 conditions, 160 runs (5 measured + 1 discarded warmup per condition). |
| `results/summary_request_budget.csv` | One row per (encoding, K, budget) condition: delivered/dropped, exact body byte range, degradation, latency and frame-age P50/P95/max. |
| `results/summary_request_budget_runs.csv` | One flat row per measured run (160), including delivered candidates, per-image ages, timings and degraded text. |
| `results/report_tables_request.md` | Generated request-level tables quoted in report section 2.6. |
| `results/raw_measurements.json` | Unmodified output of `bench_dynamic_media`: meta, 6 scene summaries, 216 conditions (198 ok, 18 rejected `TooFewFrames`), 990 timed runs (5 per valid condition), 198 OCR cases with tokens. Only the first measured repeat (repeat 1) of each of the 198 ok conditions performs the JPEG-decode + JSON round-trip self-check (198 checks). Warmup and repeats 2–5 (792 measured runs) are timed without re-running that check. |
| `results/raw_ocr.json` | Unmodified EasyOCR output for the 198 encoded images (0 case errors): per-image reading-order text, boxes, confidence, elapsed seconds, and model/runtime metadata. |
| `results/summary_conditions.csv` | One row per condition: payload bytes, P50/P95/max for every stage and age field, strict/fuzzy token recall or rejection detail. |
| `results/summary_pooled.csv` | Scene-pooled (mixed, not per-scene) stats per encoding x frame count: P50/P95/max, plus true arithmetic `*_mean_ms` for total, encode, jpeg, base64+url and json (exact integer-ns sums, ROUND_HALF_UP to 0.001 ms; payload byte means likewise integer sums half-up to 0.1 B). |
| `results/summary_tokens_n8.csv` | N=8 token hit/miss detail and reading-order OCR text. |
| `results/report_tables.md` | Numeric tables generated from the raw JSON (the report quotes them). |
| `results/environment.json` | OS/CPU/GPU/RAM/tool versions/GPU driver + selected measurement metadata. |
| `docs/figures/dynamic-media/*.png` | Payload, latency, latency-components, recall heatmap/curves, contact sheet. |

## Data definitions (also embedded in `raw_measurements.json.meta`)

* **Window**: for frame count N, the last N of the 16 frames are passed to one
  `media::encode::encode` call, so N=2/4/8/16 covers 62.5/187.5/437.5/937.5 ms.
  All encodings use `EncodeParams::default()`; the only events are the 20 manifest
  events for the `pointer` scene (moves, clicks, hover, key), which only `glyph` reads.
* **Payload**: `encoded_rgba_bytes` (pre-JPEG pixels), `jpeg_bytes` (quality 90),
  `base64_chars`, `data_url_bytes`, `image_part_json_bytes` (UTF-8 bytes of
  `{"type":"input_image","image_url":"data:image/jpeg;base64,..."}`, the on-wire JSON
  part, main payload metric), `annotation_count`, `annotation_note_bytes` (raw text
  the host would append after the image) and `image_plus_annotation_json_bytes`.
* **Timing** (per repetition, nanoseconds): `encode_ns` = `media::encode::encode` only;
  `jpeg_ns` = `media::codec::encode_jpeg(pixels,width,height,90)`; `base64_data_url_ns`
  = `adapter::base64_encode` + data URL prefix; `json_ns` = building + serialising
  the `input_image` content part; `total_ns` = their sum.  Boundary is the moment that
  one JSON part is ready to travel.  Excludes capture/scheduling, prompt text,
  annotation serialisation, the surrounding request envelope, HTTP/TLS and model time.
* **Frame age**: `newest_age_us = total_ns / 1000` (capture of the final frame to
  request-ready); `oldest_age_us = window_span_us + newest_age_us`;
  `mean_age_us = newest_age_us + window_span_us / 2`.  Raw relative offsets are in
  `conditions[].frame_offsets_from_final_us` (negative, oldest first).
* **OCR score**: normalize via uppercase ASCII letters/digits only; strict token recall
  = expected final-frame token is a substring of reading-order OCR text. Token counts per
  scene are 7/4/5/6/5/5 (total 32), so one hit contributes 1/7, 1/4, 1/5, 1/6, 1/5, 1/5
  respectively; the reported 6-scene mean is the equal-weighted mean of the six scene
  recalls, not a token-weighted mean. Fuzzy >=0.85 also accepts a single OCR box or <=4
  consecutive boxes at Levenshtein similarity 0.85. Fuzzy is only approximate string
  visibility, NOT numeric/state correctness and not conservative: across 198 cases 31
  strict misses were rescued, and 16 of those rescues changed or dropped digits
  (64->66, 87->82, 12->2, 12->10, 7 dropped, ...). Strict is the sole primary metric; do
  not use fuzzy to argue numeric correctness. Scene means are always equal-weighted.
* **Rejected conditions**: when N < `Encoding::min_frames()` the row is `status=rejected`
  with `error_kind=TooFewFrames`, never padded with duplicate frames.

### Request-level `max_images` follow-up (`raw_request_budget.json.meta`)

* **Scene / K**: `multi_region`; K in {2,4,8} images per request are the last K sampling
  windows ending at consecutive frames 16-K..15, staged oldest first, one
  `PreparedSample::Images` block of feed 0, all unpinned.  `raw` candidates use only
  their endpoint frame; `grid` candidates use the four frames ending at that endpoint
  (`EncodeParams::default()`, JPEG q90, annotations included).  `capture.feeds["latest"].count=K`.
* **Budget matrix**: Trigger `capture.budget.max_images` in {unset, 2, 4, 8} over both
  encodings and K=2/4/8 (24 conditions), plus K=8 host-level confirmation
  `HostConfig.budget.max_images` = 2, 8 and both levels set (8 conditions). 32 conditions
  x (1 warmup + 5 measured fresh-Host runs) = 160 measured runs.
* **Real request body**: each run builds a fresh Host (Probe clock, TimedDevice recording,
  offline `HttpTransport::with_backend` Recorder); `host.deliver` -> Host step/assembly ->
  Recorder `open(&HttpRequest)` sees the actual serialized `req.body`. `body_bytes` =
  UTF-8 bytes of that complete body; `image_count` = number of `input_image` content parts
  parsed from it; delivered candidates are matched by exact URL. `dropped_count` =
  requested - delivered. `degraded[]` is the real `RoundAssembled` event payload.
* **Timing boundary** (Probe microseconds, same clock Host uses): `deliver_start_us`
  before `Host::deliver`; `deliver_return_us` after it returns; `body_seen_us` inside
  `HttpBackend::open` before parsing. `dispatch_us = body_seen_us - deliver_start_us`;
  `assembly_serialization_us = body_seen_us - deliver_return_us` (black-box: host step(s),
  scheduling, assembly, image budgeting, request/body serialization and worker handoff);
  `settle_us = settled_us - deliver_start_us`.  Excludes image encode/JPEG/base64 built
  before staging, Host::new, registration, warmups and process startup.  Not a pure
  serialization microbenchmark.
* **Age boundary**: `stage_now` at block construction; `captured_us = stage_now -
  (15 - endpoint)*62.5 ms`; image age = `body_seen_us - captured_us` (anchored at the
  window endpoint); `oldest_image_age_us = max` over delivered candidates;
  `oldest_underlying_frame_age_us` additionally counts the 3 earlier grid frames
  (`(endpoint - window_start)*62.5 ms`).
* **Observed budget semantics**: Host's `apply_image_budget` uses
  `min(trigger.capture.budget.max_images, host budget.max_images)` (non-null values) and
  `trim_images` removes the first/oldest unpinned `SuffixPart::Image`; degraded text is
  e.g. `the capture budget dropped 6 oldest unpinned image(s)`. K=8 -> 2/4 drops 6/4 oldest
  candidates and keeps the last 2/4. Same delivered set yields identical image URLs.
  Body bytes are identical for all 5 repeats within each condition (min=max in every
  condition of the submitted JSON). Within this canonical raw, a systematic 1-byte
  cross-configuration difference exists only for raw: 2 images delivered (ending frames
  14,15) are 349,211 B for K=2 and K=4/M=2, but 349,212 B for K=8/M=2, K=8 Host=2 and both
  K=8 two-level orders; 4 images are 691,373 B for K=4 vs 691,374 B for K=8/M=4. Grid is
  stable at 593,154 / 1,178,602 / 2,342,664 B for those delivered counts, and 8 images are
  stable at 1,368,117 B raw / 2,342,664 B grid. The root cause of the 1-byte difference is
  not isolated; raw JSON is authoritative and summaries carry min/max. Do not treat it as
  run-to-run noise or derive a byte formula from it.
  **Cross-experiment note:** the budget-modes suite on HEAD 8bda240e measured raw AND grid
  2/4-image bodies 1 B below this canonical raw for the same delivered subsets (e.g. raw
  349,211 vs 349,212 and 691,373 vs 691,374; grid 593,153 vs 593,154 and 1,178,601 vs
  1,178,602). The canonical raw is unchanged; the 1-byte difference is therefore not
  exclusive to the raw configurations of this canonical raw and its source remains
  unisolated. Use each raw as the authority for its own experiment.


### Budget-modes follow-up (`raw_budget_modes.json.meta`)

* **Scene / K**: `multi_region`, fixed K=8 raw/grid candidates identical in definition to the
  K=8 candidates of the request suite: last 8 sampling windows ending at frames 8..15,
  oldest first; raw = endpoint frame only, grid = four frames ending at the endpoint;
  kWh=`EncodeParams::default()`, JPEG q90, annotations included; one `PreparedSample::Images`
  block of feed 0, `latest.count=8`. 32 conditions x (1 warmup + 5 measured fresh-Host runs)
  = 160 measured runs.
* **max_bytes thresholds**: Trigger `capture.budget.max_bytes` is the exact sum of the data-URL
  string lengths of the last m candidates, m in {4,2,1}. Host's `image_bytes` measure counts
  the image/origin URL string length, not the whole `req.body`: raw m=4 limit 685,936 B vs
  actual body 691,373 B. Values are frozen from `meta.candidate_costs[].data_url_bytes`.
* **max_tokens thresholds**: Trigger `capture.budget.max_tokens` is the exact sum of the Host
  visual-token estimate for the last m candidates (m in {4,2,1}):
  `ModelLimits::default()` (deepseek preset) `image_tokens(ImageShape(w,h,Detail::High))` =
  559 per raw image (1280x720) or 561 per grid image (1282x722). This is the Host's image
  token estimate only: `round_input_tokens` from `RoundAssembled` also includes text/tools
  and is not a provider bill.
* **pinned cases** (Trigger max_images=2, both encodings): unpinned control; pin oldest #0;
  pin oldest #0/#1; pin newest #7; pin oldest #0/#1/#2 (three pinned against limit 2).
  The flag is set on `PreparedImage.pinned`. `trim_images` removes only the first/oldest
  UNPINNED `SuffixPart::Image`: pinned images are always delivered, pinning old ones can
  push out newer images, and three pinned images against max_images=2 are over-delivered as
  3 images with a real `degraded` entry `the capture budget of 2 images cannot be met: every
  remaining image is pinned` (plus the dropped-unpinned message). This is not a rejection;
  max_images is a best-effort trim, not a hard cap.
* **combinations**: Trigger `img4_bytes2_tokens4` (bytes binds, final last 2),
  `img6_bytes4_tokens4` (bytes/tokens tie, final last 4), `img1_bytes4_tokens4` (images binds,
  final last 1); plus Trigger max_images=4 with Host max_bytes=last2 or Host max_tokens=last2
  (Host/Trigger min, final last 2). All combination candidates are unpinned.
* **Checks / fields**: each run builds a fresh Host (Probe clock, TimedDevice, offline
  HttpBackend Recorder) and reads actual `req.body`; delivered candidates are matched by
  exact URL; `RoundAssembled.data.degraded[]` is recorded verbatim; `expected_matches`
  compares actual order to the frozen prediction and is true for all 160 runs. The analyzer
  independently checks that every non-null threshold is an exact candidate suffix sum
  (56 checks, bad 0) and writes `summary_budget_modes.csv` (32 conditions) and
  `summary_budget_modes_runs.csv` (160 runs). Frame ages use the same capture-to-request-ready
  boundary as the request suite; tokens are also recorded as `round_input_tokens`,
  `round_total_tokens` and `round_blocks`.
* **Scope**: one scene, raw/grid, K=8, q90, default grid parameters; pinned only with
  max_images=2 (not combined with max_bytes/max_tokens), no mixed encodings, other K,
  other scenes/resolutions or history prefixes. Actual body bytes differ from the
  canonical §2.6 raw by 1 B for the same delivered subsets on this HEAD; the canonical raw
  is unchanged and each raw is the authority for its own experiment.

## Measured machine (2026-12-29, Asia/Shanghai)

Windows 11 26200 x64; AMD Ryzen 9 7940HX (16 cores / 32 threads); 16 GB RAM;
NVIDIA GeForce RTX 4060 Laptop GPU 8188 MiB (driver 610.62, CUDA 12.6); rustc/cargo
1.96.0; Python 3.14.4; torch runtime 2.14.0.dev20260613+cu126; EasyOCR 1.7.2;
Pillow 12.2.0. Benchmark `started_unix_s` 1798557386 -> 2026-12-29 23:16:26+08:00,
finished 23:16:46 (20 s); OCR 198 images sum 100.8 s plus 2.0 s reader load.
Request-level follow-up: 2026-12-30 00:22:51-00:23:31 +08:00 (40 s), same machine/build;
see `raw_request_budget.json.meta`.
Budget-modes follow-up: 2026-12-30 10:45:25-10:45:34 +08:00 (9 s), same machine;
see `raw_budget_modes.json.meta`.
See `results/environment.json` for exact fields.

## Notes

* Results are one machine / one session; CPU was not isolated from other team tasks.
  Use comparisons within this table, not absolute cross-machine comparisons.
* OCR is a proxy for whether the visible text/status survives the encoding.  It is not
  a VLM, not an action-success measure, and makes no claim about model reasoning.
* For `grid`, OCR sees all four cells, so a token hit does not prove the final cell
  (bottom-right) was read; see the report limitations.
* Request-level follow-ups were each run once (5 repeats per condition) on the shared
  machine; dispatch/assembly wall times are noisy (5 repeats; order not randomized).
  Body bytes are deterministic within each condition; the 1-byte difference described
  above remains unisolated (the budget-modes suite on HEAD 8bda240e is 1 B below the
  canonical raw for same raw/grid delivered subsets). §2.6's max_images suite is
  un-pinned (K=2/4/8); §2.7's budget-modes suite adds `max_bytes`, `max_tokens`, pinned
  and combinations only for K=8 raw/grid on `multi_region`. Pinned is retained even when
  it leads to retaining older images, and three pinned images against max_images=2 are
  over-delivered as 3 images with an explicit unmet-budget degraded message (not a
  rejection and not a hard cap). Mixed encodings/scenes, other K/resolutions and
  history prefix reuse are untested; a systematic P50 reduction was not established at
  0.1 ms scale.
