# Reproducible local checks

Run these commands from the repository root. Use a recent Rust toolchain, a C/C++ compiler for bundled SQLite, a writable temporary directory and Node.js 24. Use `npm ci` for the locked adapter dependency. The first build needs network access to the package registries. No model key is required.

| Command | Scope | Expected signal |
| --- | --- | --- |
| `cargo run --locked --manifest-path kernel/Cargo.toml --example tg_demo` | Timer, request assembly, scripted decisions, commit and renewal | Five independent branches |
| `cargo check --locked --manifest-path kernel/Cargo.toml --all-targets --all-features` | Compile all targets | Successful exit |
| `npm test` | Library, contract, model rounds, streaming, input, transport, concurrent archive selection and checkpoint recovery | Each active suite passes |
| `npm run test:resident` | Release host processes with local model and device fixtures | 11 active cases. Browser cases are marked ignored |
| `npm run test:ring2` | Local Chrome page and one streaming action | `panel_applied_before_completion=true` |
| `npm run test:browser` | All ignored browser cases from both Chrome modules | 14 cases including pixel-only canvas changes and active vision |

The browser checks require Google Chrome. They use an isolated test page. Some cases send keyboard or pointer input to the browser fixture. Keep the default headless mode during other work. Do not pass private paths or real API keys.

Run `npm run test:browser -- wave2_active_vision` to check the 1,500 ms evidence window. A fresh, ephemeral ROI permits one click and the next view shows the new page. A committed image from the previous 2,500 ms tick or a click delayed by 2,700 ms produces one stale rejection and no adapter action. Set `HRT_TEST_SLOW_VISION_CLICK=1` to hold the successful click round open for 2,700 ms after navigation and verify that the next dependent round waits for completion.

## Focus a change

```sh
cargo test --manifest-path kernel/Cargo.toml --locked --test contract_doc --test contract_tg
cargo test --manifest-path kernel/Cargo.toml --locked --test ring_autonomy
cargo test --manifest-path kernel/Cargo.toml --locked --lib panel_cursor
```

After dependencies have been fetched, add `--offline` to Cargo commands. The default features include the browser host, SQLite archive and HTTP transport. A feature-minimal host is outside the supported alpha configuration.

For a broader check use `cargo test --manifest-path kernel/Cargo.toml --locked --release --all-features --tests --no-fail-fast -- --test-threads=1`. Review the test set first. Some integration tests start subprocesses, manage local worker jobs, open loopback sockets or use an installed browser. Platform-specific tests and intentionally ignored cases require separate attention.

On Windows the default test set now actually compiles and launches the reviewed Managed Windows worker E2E cases — `kernel/tests/host_program.rs`: `managed_roi_from_program_ctx`, `managed_roi_tiles_and_relay`; and **all 29 tests in `kernel/tests/managed_lifecycle.rs`** (including the former compile timeout/failure/resource-limit/cancel, async deploy, retention, crash, watchdog, cancel/revoke, exclusive-instance, quota, queued-call, hang-fallback and switch-limit E2E). They are `#[cfg(windows)]` where they compile/launch reviewed workers and carry no `#[ignore]`; non-Windows builds omit those worker tests and never launch a Windows worker. They need `rustc` on `PATH` and a normally writable Windows user `%TEMP%`/deployment root; **no external `icacls` or TEMP environment override is needed** because the formal host automatically sets an inheritable Low mandatory label only on its newly created disposable staging/TrustedLowIntegrity `v<id>` directories (see [MANAGED.md](MANAGED.md) for the exact scope and same-user Low-IL TOCTOU residual). **Timing-sensitive risk:** eight managed_lifecycle cases (`compile_timeout...`, `compile_resource_limits...`, `cancelled_build...`, `watchdog_isolates...`, `watchdog_restarts_hung...`, `hang_detection...`, `cpu_quota...`, `output_quota...`) depend on wall-clock/scheduling/CPU or output limits with their original generous assertions/limits unchanged; extreme shared-load or slow CI can make them flaky, so retain raw failure logs and diagnose rather than weakening limits.

The default test run skips the Chrome fixtures. Use the browser command above for the current Chrome suite. Other suites with ignored cases include `host_process`, `isolation_untrusted`, `programs` and `w6_context`. Check each suite's prerequisites before using `--include-ignored`.

## Regenerate the contract

The source of truth is the Rust field registry and generator. In PowerShell, run the following from the repository root and inspect the diff.

```powershell
$env:HR_CONTRACT_DOC_WRITE = '1'
try {
  cargo test --locked --manifest-path kernel/Cargo.toml --test contract_doc contract_doc_is_current
} finally {
  Remove-Item Env:HR_CONTRACT_DOC_WRITE
}
cargo test --locked --manifest-path kernel/Cargo.toml --test contract_doc --test contract_tg
git diff -- docs/CONTRACT.md
```

## Interpret timing failures

Write down the first failure before retrying. Record host start, Trigger registration, due time, capture start and completion, observation age, request dispatch, action receipt and stream completion. Distinguish a startup offset from a slow capture and from stale policy. The local fixture grants extra lead time to a static page. Re-evaluate that tradeoff for moving targets. Report P50/P95/P99, sample count and throughput per class for performance comparisons.

## Offline HTTP image delivery

To check what reaches the HTTP backend, run the real host and serializer with
a recording backend. No browser, provider key or network is needed.

```sh
cargo run --release --locked --manifest-path kernel/Cargo.toml --example bench_image_delivery -- 4 --verify --paired --router
cargo run --release --locked --manifest-path kernel/Cargo.toml --example bench_image_delivery -- 100 --paired --eight > samples.csv
```

The first run checks the order and exact URLs of 0, 1 and 8 prepared JPEGs
through the router. Drop `--router` to use HTTP directly. Run verification
separately because parsing the body adds work. The second run records only
the eight-image case. Each iteration settles before the next one starts.

All times are microseconds from the first Trigger delivery. `deliver_us`
ends when the host returns to its caller. `open_us` ends when the complete
serialized body is available to the backend, possibly before the caller
returns. `body_bytes` is the length of that body. With `--paired`, each
image request is followed immediately after delivery returns by a separate
text Trigger. `light_us` includes that initial wait and ends at the text
request's backend entry. It is zero when no neighbor is requested.
`settle_us` covers all rounds in the iteration, including local completion
and history work. The backend supplies a scripted completion without an
action. These clocks exclude live capture, network and provider inference.

Compare the same fixture and flags in alternating checkout order. Keep
failed runs, including the iteration and Trigger state on a refused
delivery. Report cold samples, tails and neighbor latency separately.
Also run `bench_host` M3 to check custom transports that require owned
requests. Its clock ends at the scripted transport entry, before HTTP
serialization. With the shared-dispatch capability check, custom transports
assemble owned URLs directly (no slot construction or deferred restore), while
built-in HTTP/router routes keep shared snapshots. Report both separately and
keep failed runs; neither measurement establishes real time to first action.

## GPerf pilot harness (bench_gperf)

`kernel/examples/bench_gperf.rs` is the controlled eight-image pilot for the
G-Perf measurement line. It reuses the synthetic prepared-image fixture and
drives the public Host -> built-in HTTP -> recording backend path; it does not
use a GPU, cloud, network or real model. Configurations are `T0` (light
control), `T1` (eight-image same-origin; controlled hot only with
`--freeze-host-clock` plus warmup), `T2` (fresh origin forced miss),
`T3` (cold process), `T5-hit` and `T5-miss` (paired sequential light ping).
Classes come from the Trigger handle and a unique prompt marker, not body
length.

```sh
cargo run --release --locked --manifest-path kernel/Cargo.toml --example bench_gperf -- \
  --config T2 --count 4 --warmup 0 --verify --raw verify.jsonl --summary verify.summary.json
cargo run --release --locked --manifest-path kernel/Cargo.toml --example bench_gperf -- \
  --config T2 --count 100 --warmup 0 --raw run.jsonl --summary run.summary.json --meta run.meta.json
```

Run `--verify` in a separate process; it parses the body and checks the image
URL order/count, so timed runs must not pass it. In v3 raw, timed runs carry
`verify_required=false` and `verify_ok=null`; a verify run carries
`verify_required=true` and requires `verify_ok=true`. `--freeze-host-clock` fixes
only the Host logical clock used to build requests; it is a controlled
diagnostic for the encoded-body hit path, not production clock semantics. The
pilot does not claim a P99 target; formal release runs need 5 independent
processes x 10,000 observations per configuration.

Backend selection is `--backend-mode done|text|action|fail` (default `done`,
also recorded in meta as `backend_mode`). `done` is the original
completion-only `DONE_SSE`; its token/action/TTFA fields are null.
`text`, `action` and `fail` select local scripted SSE fixtures, never a
Provider: `text` emits a token stream and exercises the positive
`first_token_us` path; `action` emits a `move` function call (a non-element
pointer tool, since the fixture has no scene element) followed by completion
and exercises positive `first_action_us`/`ttfa_us` through a real effect
dispatch; `fail` emits `response.failed` and is expected to produce a real
`round.aborted` row and exit 1. These arms are mechanical diagnostic probes,
not Provider latency or benchmark acceptance arms. The bounded immediate host
steps below are only used when an LLM round is still live after a step (the
`action` path); they are not sleeps, a sampling cadence or wall-clock polling.

### Instrument modes, timing fields and failure exit

`--observer-mode auto` is the default: it resolves to `lean` for timing runs
and `full` when `--events` or `--stage-probe` is requested, so diagnostics
never silently lose their event log. `--observer-mode full|lean` and
`--lean-observer` select explicitly. `lean` is a reduced synchronous
EventObserver, **not observer-off and not product-only latency**. Its callback
still runs for every event and does a kind match; irrelevant events perform no
EventLog allocation, clock read, lock or per-event atomic. Round start/commit,
first-token, first-action, `round.timeline`, terminal and effect-progress
events still do their small bookkeeping (the first six read the Probe clock
and lock a state map; effect progress only calls `StopHandle::wake`). All such
observer work is inside `T_local_finish` and must not be described as
zero-observer or observer-free. Lean has no per-event event counter, so meta
`observed_events` is `null` (and `observer_event_log_records` is 0); full
reports the retained EventLog count as `observed_events`. `full` records an
EventLog row and clock read for every event; it is the only mode accepted with
`--events` or `--stage-probe` (explicit lean plus either is a CLI error). Raw
and meta record the resolved `observer_mode`. Lean and full are different
instruments: never mix their numbers in one comparison or in one pooled
summary, and use the same mode for both arms.

`--stage-probe PATH` writes one JSONL row per measured iteration
(`gperf-stage-probe-v1`) with EventObserver receipt timestamps for existing
events relative to heavy/light start. It is harness-observable stage timing
(trigger/round/effect/terminal plus `round.timeline`), not internal
kernel-function probe points; rows are buffered and written after the measured
loop. Use it in small diagnostic windows, not as a formal arm.

Timing is always from real Probe time. `T_local_finish` is the synchronous
EventObserver time at `round.finished`/`round.aborted` minus the real time just
before that leg's `Host::deliver`. `T_ser` is `Recorder.open` real time minus
the same start. `T_quiescent` is the first real time after the terminal event
when Host rounds are empty, bridge outstanding is zero, transport `in_flight`
and `lanes_busy` are zero, and the archive has made every write visible. After
a host step, harness waits call the existing
`HttpTransport::wait_quiescent(remaining)` and
`ArchiveHost::await_writes(remaining)` with one shared `--timeout-ms` deadline,
then recheck the full predicate; only residual Host/device work uses the Host
StopHandle notification. No fixed sleep or 100 ms polling bound is used. After
a host step, if an LLM round is still live, up to four immediate synchronous
host steps let an already-woken action round finish internal transitions
(completion-only rounds return on the first step and never enter this loop);
these are host work, not sleeping or a sampling interval. Raw
rows record `terminal_wait_us`, `quiescence_timeout`, and `quiescence_waits`
(`transport_idle_us`, `archive_visible_us`, `host_stop_us`, calls and sequence).
A deadline expiry records `quiescent=false` and `quiescence_timeout=true`,
keeps the raw row and makes the process exit 1; it is not a completed cleanup.
Old pilot quiescent columns taken before this fix are diagnostic only and are
not precise idle times.

Sample schema is `gperf-sample-v3`; every added v2/v3 field is
optional/defaulted only so v1/v2 raw still loads in `--summarize`. v3
semantics fail closed where signals are required; v1/v2 compatibility is
described below. Additive fields:

- Prep and cycle: `prep_started_us` is taken at iteration start before
  force_miss staging, open-counter reset and stat snapshots; `prep_us =
  started_us - prep_started_us`; `prep_inclusive_finish_us = finished_us -
  prep_started_us`; `iteration_cycle_us = quiescent_at_us - prep_started_us`
  (null when quiescence timed out). Forced-miss staging is therefore not
  silently outside all reported cost. One-time run costs are itemized in meta
  as `fixture_prepare_us` and `host_setup_us`; `run_wall_us` covers Probe
  creation through Host drop. The primary series stays `local_finish_us`.
- T5 pair: `pair_arrival_offset_us = light.started_us - heavy.started_us`,
  `pair_complete_us = max(heavy.finished, light.finished) - heavy.started_us`
  (only when both terminals exist), and `pair_arrival_planned_offset_us`.
  These three pair metrics are stored **only on the primary/heavy row**
  (`pair_metrics_owner="primary"`); light rows leave them null, so
  `pair_complete_us.n` / `pair_arrival_offset_us.n` in the heavy class is the
  unique pair count. Never add pair counts across heavy and light classes
  (light has n=0). By default light is delivered immediately after heavy's
  synchronous deliver returns, so the offset depends on that duration and is
  recorded. `--pair-arrival-offset-us N` (paired configs only) waits until
  heavy.started + N when still ahead, so actual >= planned and both are in raw.
  N is validated at parse time as <= 1,000,000 us and <= `--timeout-ms` * 1000
  regardless of argument order. This remains a synchronous sequential pair;
  the wait is a bounded busy-spin lower bound, not natural simultaneous
  arrival and not open-loop load.
- First token/action: `first_token_us` / `first_action_us` are observer real
  times of `round.first_token` / `round.first_action` minus the leg start.
  `ttfa_us` and `opportunity_ttfa_us` are kernel `round.timeline` host-clock
  anchors (`sent_us -> first_action_us`, `opportunity_us -> first_action_us`)
  and are populated only on a real (non-frozen) host clock when an action
  exists. Missing stamps remain null and are never inferred. Default
  `--backend-mode done` has no tokens or action, so these are null; scripted
  `text` populates first_token and scripted `action` populates
  first_action/ttfa as local positive-path diagnostics. `T_local_finish` is
  the primary local completion proxy and no Provider TTFA is claimed. These
  local fields are never Provider TTFA.
- Cache expectation: `cache_expectation` is ineligible | dynamic | observed |
  hit_required | miss_required. `hit_required` (T1/T5-hit with
  `--freeze-host-clock`) and `miss_required` (T2/T5-miss) are strict: the
  summary requires `cache_expected_ok=Some(true)`. `false` is
  `cache_expected_mismatches`; null/missing is `cache_expected_missing` and
  also fails. A strict expectation on an ineligible row, an eligible row
  claiming `ineligible`, or an unknown value is `cache_signal_invalid` and
  fails. Real-clock T1/T5-hit are `dynamic` and classified only from raw
  hits/misses, never counted as strict. v2/v3 rows must carry an explicit
  `cache_expectation`; v1 rows without it are `legacy_unknown` and stay
  non-strict. Per-class `cache_expectation_counts` shows the distribution of
  all rows (including `legacy_unknown`). `cache_expected_checked` counts strict
  rows only. `warmup_hit_confirmed` and `hot_arm_eligible` (freeze + hit config
  + warmup hit) remain in meta; a controlled hit arm needs freeze plus warmup
  and strict rows.
- Verify: every v3 row carries `verify_required`. A timed run writes
  `verify_required=false`; a non-null `verify_ok=Some(true)` on such a row is
  an inconsistency, `verify_signal_invalid`, and fails. A verify run writes
  `verify_required=true` and passes only with `verify_ok=Some(true)`; null is
  `verify_missing_required` and false is `verify_failures`. A missing v3
  `verify_required` is also invalid. Any row with `verify_ok=Some(false)`
  always fails as `verify_failures` (checked before the required flag),
  including v1/v2. v1/v2 have no `verify_required` and are not reclassified merely for
  lacking it; their explicit false still fails. Summary reports
  `verify_required_rows`, `verify_failures`, `verify_missing_required` and
  `verify_signal_invalid`.
- Delta scopes (v3): `cache_delta_scope="leg"` and the four
  `cache_*_delta` values are per leg. Only the cache-eligible primary row
  owns lookup deltas; light/ineligible paired rows are zero. Class cache sums
  still filter `cache_eligible` rows. `transport_delta_scope="iteration"`:
  `requests_delta`, `completed_delta`, `failed_delta`,
  `cancelled_delta` are whole-iteration transport totals duplicated on both
  paired rows and must not be summed across paired rows.
  `leg_requests=open_count` and `leg_finished` (true only for
  `round.finished`, any kernel outcome) carry the per-leg facts that can be
  attributed without guessing. v2 raw lacks these scope markers and carried
  iteration cache totals on both rows; treat its cache deltas as legacy and
  do not aggregate raw v2 rows by adding both legs.
- Run completeness (v3): every measured raw row carries
  `run_rows_expected = count * legs` and a zero-based `run_row_ordinal`.
  Offline per-run checks require both fields on every v3 row, one consistent
  expected value, observed v3 row count == expected, and ordinals exactly
  `0..n-1` once each. Otherwise the run gains
  `run_completeness_metadata_missing=...`, `inconsistent_rows_expected=...`,
  `incomplete_run_rows=...` or `row_ordinals_invalid=...`, and the top-level
  `failed`/exit are 1. This catches a truncated non-empty member and field
  stripping, not only zero-line files. v1/v2 raw predates these fields and is
  not retroactively judged by them (legacy completeness remains unknown).

Summary schema is `gperf-summary-v3`. Per class it records `tasks`,
`completed`, `non_completed`, `outcomes`, per-metric `coverage`
(`{present, missing}`), and nearest-rank quantiles whose `n` is that metric's
denominator (never silently tasks). `local_finish_us` keeps failed rows that
have a terminal stamp. `row_is_failure`, class/run summaries and process exit
all share the same verify/cache helpers (never an exit path that defaults a
missing signal to pass). A round.finished is `completed` only when its
`kernel_outcome` is `Continued`; `Stale`, `Stopped`, `ScheduleGrace`, other
values and missing outcome become `kernel_stale`, `kernel_stopped`,
`kernel_schedule_grace`, `kernel_not_continued` and `kernel_outcome_missing`;
`round.aborted` stays `aborted`. `failed` and `failure_reasons` mark every
non-completed outcome, verify failures/missing/invalid signals, quiescent
timeout, missing `local_finish_us`, completed row missing `ser_us`, strict
cache mismatch/missing signal, missing/unknown/invalid cache expectations,
and empty raw file members / mixed configs, observer modes or sample schemas.
The same rule drives process exit 1, as do a missing row / row-count mismatch /
harness abort. Failed rows stay in raw and denominators: no filtering,
winsorizing or rerun-to-green.

Offline summary schema is `gperf-offline-summary-v3`. It adds `empty_files`,
top-level `failed` and `failure_reasons`. The top-level failed state is true
when any input file has zero valid JSONL rows (`empty_raw_file:<path>`), no
runs exist (`no_runs`), any run has failed (including a truncated or
metadata-stripped v3 run reported by `run[<run_id>]: incomplete_run_rows=...`),
or the pooled run itself has failed
— including when every individual run looked green, e.g. `pooled:
mixed_configs=2`, `pooled: mixed_observer_modes=2` or `pooled:
mixed_sample_schemas=2`. Run reasons are prefixed `run[<run_id>]: ...` and
pooled reasons `pooled: ...` so the source is unambiguous. `--summarize`
exits 1 whenever this top-level `failed` is true; empty and failed members are
never silently dropped.

ABBA/BAAB stays an external runner responsibility: one process and `run_id`
is one arm slot; GPerf does not schedule or label arms itself. Predeclare the
arm order outside raw, keep every slot, and compare only same-mode, same-config,
same-toolchain runs. No threshold is changed here and no 1ms result is
asserted.

## Measure durable Host steps

Run `cargo run --release --locked --manifest-path kernel/Cargo.toml --example durable_step -- 32 256`.
The arguments select the number of idle external Triggers (1–32) and synthetic
historical device records (0–256). The fixture uses a temporary archive and
checkpoint, skips five warmup steps and prints 50 CSV rows with Trigger count,
history length, step index, elapsed microseconds and revision delta. It verifies
both the write-ahead and final save advance the revision on every idle step.

Compare 1 and 32 Triggers with empty and full history on the same local volume.
Alternate build order across repetitions, keeping storage outliers. Report
medians and tails separately. This measures synchronous checkpoint overhead.
Model latency, action dispatch and real power loss require separate tests.
