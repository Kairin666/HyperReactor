# Local OCR operator (CUDA-only) and shared change-watch semantics

**Status: additive prototype, verified through the public Host/ProgramCtx API and an independent bridge. No Host scheduling, Trigger contract or authorization code was changed.**

**Post-review revision (2026-12-30):** the worker child now starts with a scrubbed allowlist environment (not the Host environment); the high-priority cancellation test waits for the ready line plus a fake-worker start marker written immediately before its 5 s sleep and checks the PID before/after; response lines are read with a real bounded reader; stdin writes are bounded by the request deadline and cancellation; and ready-field validation is stricter. Details and new deterministic bridge tests are below.

**Polish pass (task-18, 2026-12-30):** the child-environment test moved to its own single-test integration target `local_ocr_env.rs`; process-wide env mutation no longer shares a process with the parallel bridge tests. Added recognize response-wait timeout/cancel coverage using fake `--mode hang`, and four more poisoned-result anomalies (`reserved_over_budget`, `nan_confidence`, `text_too_long`, `too_many_regions`). No change to `kernel/src/local_ocr.rs` or the real worker.

**Warm-reuse evaluation (2026-12-30):** the canonical `--self-test` evidence already measured six in-process `recognize_raw` calls after one model load, but the Rust `OcrWorker` path had no same-instance multi-request test and the real-GPU operator test spawned one worker per round. Added a deterministic fake-worker test (lifecycle log: one `ready` per child, same PID across two consecutive successful `recognize` calls, then poison after cancel/malformed result with no retry/respawn), an ignored real-GPU test that reuses one `OcrWorker` for six sequential recognizes on the synthetic UI fixture, and a sanitized summary evidence file. `kernel/src/local_ocr.rs` and the Host integration are unchanged; the production program still spawns one worker per Program round.

A change-driven watcher can hand one changed-region frame to a local EasyOCR
worker on CUDA and publish only the permitted structured result. This is the
roadmap item "local OCR or object detector to a real downstream Trigger": the
beneficiary is a user who wants readable text from a changing UI without
sending raw screenshots to a cloud model, while keeping the same stop, edit,
revoke, expiry and priority rules as every other Trigger round.

The raw RGBA frame stays on localhost between the Host and the worker. The
worker opens no socket, has downloads disabled, and returns only text, bbox,
confidence and numeric timing/memory metadata. The downstream signal carries
only the sanitized schema below.

## Files

| File | Role |
| --- | --- |
| [ocr_worker.py](../tools/local_ocr/ocr_worker.py) | CUDA-only EasyOCR 1.7.2 worker. Newline JSON on stdin/stdout, explicit VRAM budget, typed refusals, synthetic evidence self-test. |
| [fake_ocr_worker.py](../tools/local_ocr/fake_ocr_worker.py) | Same protocol without torch or a GPU. Used only by the deterministic Rust tests. |
| [local_ocr_warm_gpu.rs](../kernel/tests/local_ocr_warm_gpu.rs) | Ignored real-GPU warm-reuse probe: one `OcrWorker::spawn`, then six sequential `recognize` calls on that same handle over the synthetic UI fixture. Prints a sanitized JSON summary and optionally writes it to `HR_LOCAL_OCR_WARM_EVIDENCE_OUT`. Not in default runs. |
| [make_fixture.py](../tools/local_ocr/make_fixture.py) | Draws the deterministic 960x540 synthetic UI screenshot (5 known lines, one Chinese) with Pillow. Not a user capture. |
| [local_ocr.rs](../kernel/src/local_ocr.rs) | Independent Rust bridge: spawn, handshake, strict schema validation, expiry checks, child kill on cancel/timeout, typed errors. Additive `pub mod local_ocr;` in lib.rs only. |
| [local_ocr_operator.rs](../kernel/tests/local_ocr_operator.rs) | Real Host + in-process Program tests for the shared semantics; two ignored real-GPU tests. |
| [local_ocr_bridge.rs](../kernel/tests/local_ocr_bridge.rs) | Deterministic bridge boundary tests (safe with default parallel threads): bad-ready/bad-result rejection, worker crash EOF, oversized line, stalled-stdin write timeout/cancel, hanging-worker recognize-wait timeout/cancel, and same-worker consecutive reuse plus poison-after-cancel/malformed without retry (lifecycle log proves one PID/one ready). |
| [local_ocr_env.rs](../kernel/tests/local_ocr_env.rs) | Single-test integration target for the real-subprocess env-scrub canary test. The process-wide env mutation is confined to this binary's only test, so Cargo's default parallel threads are safe; `--test-threads=1` is not needed. |
| [gpu-easyocr-2026-12-29.json](../tools/local_ocr/evidence/gpu-easyocr-2026-12-29.json) | Raw six-run real-GPU self-test evidence. |
| [gpu-refusals-2026-12-29.json](../tools/local_ocr/evidence/gpu-refusals-2026-12-29.json) | Raw real-worker refusals for tiny budgets, oversized budget and hidden CUDA. |
| [gpu-warm-reuse-2026-12-30.json](../tools/local_ocr/evidence/gpu-warm-reuse-2026-12-30.json) | Sanitized real-GPU summary from the ignored Rust-bridge warm-reuse test: one spawn, six sequential `recognize` calls on one `OcrWorker`; timings, memory, texts and region counts only. |

## Data flow

1. The existing change watcher detects a settled changed region and dispatches
   the Program Trigger with its sample. The in-process Program body calls
   ProgramCtx::change_frame(). The Host checks live RUN, VIEW and CAPTURE
   rights, the declared capture region/feed, scene identity and the frame age
   bound (half-open, matching the existing action evidence gate).
2. The program passes that frame's RGBA8 bytes, width/height, frame generation
   token and a wall-clock expires_at_ms to OcrWorker::recognize. OcrWorker is a
   child of the program thread; it is not a Host runner and does not touch
   Trigger state.
3. The Python worker validates the request and its expiry, runs EasyOCR on
   CUDA, re-checks expiry after inference and returns a structured line.
4. The Rust bridge validates the echoed request/generation/expiry, region
   schema, finite confidence in [0,1], four bbox points, memory budget and
   delivery expiry. A stale or malformed response becomes an explicit error
   or Expired outcome, never text.
5. The program calls ProgramCtx::signal("ocr.result", result.signal_payload()).
   The existing Host path re-checks the round's frame evidence deadline, scene
   generation, live SIGNAL right and cancellation at commit. A refused signal
   returns delivered = 0 and is recorded as intent.refused with
   stale_frame_evidence where applicable; the listener never starts.
6. A downstream Trigger registered for source Signal "ocr.result" receives the
   sanitized payload. Nothing else receives the frame.

The downstream payload is exactly:

    {"kind":"ocr.result","operator":"local_ocr.easyocr",
     "generation":5,"expires_at_ms":1767...,"width":960,"height":540,
     "regions":[{"text":"Save Changes","bbox":[[83,326],[365,326],[365,388],[83,388]],"confidence":0.7956}]}

There are no pixels, base64, paths, request id, memory numbers or credentials
in this signal. Failed local runs use the separately named signal "ocr.failed"
(see cloud fallback below). Worker result records returned to Rust include
numeric latency/memory diagnostics, but signal_payload() drops them.

### generation and expiry semantics: two independent layers

* The worker contract takes generation = the changed frame's sequence token
  handed in by the program (StoredFrame::sequence from change_frame) and
  expires_at_ms = wall clock at issue + the program's validity window. Both
  are echoed unchanged; the bridge checks the echo and the worker refuses a
  request started at/after expiry. A result completed at/after expiry is
  discarded. The bridge also refuses before dispatch and discards a result
  that expires while in transit. An expired outcome carries no regions.
* Independently, the Host enforces its own frame evidence deadline
  (captured_us + declared max_age), its scene generation and config version,
  and the live permission check. These are not derived from the worker's
  generation number. If OCR finishes after the changed frame is no longer
  fresh or the scene moved, ProgramCtx::signal returns delivered = 0 and the
  audit event is intent.refused / op=signal / reason=stale_frame_evidence.
  A worker-reported generation is therefore a provenance token for consumers,
  not an authorization. The public ProgramCtx does not expose the Host's
  private scene-generation counter; the tests move the real scene and observe
  the Host refusing the old result.

## Worker protocol (version 1)

Launch: python tools/local_ocr/ocr_worker.py --vram-budget-mib 1024 [--model-dir ~/.EasyOCR/model] [--languages ch_sim,en] [--max-frame-bytes 25165824] [--min-confidence 0.0] [--self-test --runs N]

Startup: one JSON object on stdout:

    {"type":"ready","protocol":1,"engine":"easyocr","engine_version":"1.7.2",
     "torch_version":"...","cuda_version":"12.6","device":"cuda:0",
     "device_name":"NVIDIA GeForce RTX 4060 Laptop GPU","languages":["ch_sim","en"],
     "vram":{"budget_mib":1024,"total_mib":8187.5,"free_mib_before_load":7106.0,
             "allocated_mib":102.84,"reserved_mib":148.0},
     "models":{"detector":"craft_mlt_25k.pth","recognizer":"zh_sim_g2.pth","quantize":true},
     "model_dir":"~/.EasyOCR/model","load_ms":1478.49,
     "network":"offline_downloads_disabled"}

Fatal startup refusal: {"type":"error","code":"cuda_unavailable|vram_insufficient|cuda_oom|model_missing|vram_budget_exceeded|...","message":"...","details":{...}} then a non-zero exit. The bridge maps these to typed OcrError values and reaps the child before returning.

One request per stdin line:

    {"type":"recognize","request_id":"ocr-5","generation":5,
     "expires_at_ms":1798558676838,
     "image":{"format":"rgba8","width":64,"height":48,"data":"<base64 RGBA8>"}}

Responses use the same request_id/generation/expires_at_ms:

* ok: {"type":"result","status":"ok","request_id":"ocr-5","generation":5,"expires_at_ms":...,"completed_at_ms":...,"width":64,"height":48,"regions":[{"text":"...","bbox":[[x,y],[x,y],[x,y],[x,y]],"confidence":0.98}],"latency_ms":...,"memory":{"budget_mib":1024,"peak_allocated_mib":...,"allocated_mib":...,"reserved_mib":...,"free_mib":...}}
* expired: status "expired", reason expired_before_inference | expired_after_inference (plus bridge-side expired_before_dispatch | expired_after_inference | expired_on_delivery), observed_at_ms; no regions.
* refused: status "refused", code (for example cuda_oom, vram_budget_exceeded, invalid_request, frame_too_large, worker_internal), message, cpu_fallback:false, retry_local:false; no regions.
* malformed input lines: {"type":"error","code":"invalid_json|invalid_request|frame_too_large","message":"..."}.

Exit codes: 0 normal; 1 bad args; 2 cuda_unavailable; 3 vram_insufficient;
4 model missing/load failure; 5 vram_budget_exceeded; 6 cuda_oom; 7 internal.

Bridge-side bounds: request_id 1..64 ASCII [A-Za-z0-9-_.:], dimensions
1..=4096, RGBA length exactly w*h*4 and <= max_frame_bytes (default 24 MiB),
at most max_response_bytes (default 4 MiB) of each response line, <= 256
regions, <= 2048 chars per region; unknown or non-finite numbers, mismatched
echoes and memory above the configured budget are invalid_worker_response.
The reader uses BufReader::fill_buf and grows a line Vec only up to
max_response_bytes; an unterminated over-limit line sends TooLong immediately,
is rejected as invalid_worker_response (message names the cap) and kills the
worker without waiting for the request timeout. This is now a real allocation
bound, not a post-read length check. Worker stderr is diagnostic only and is
capped at 64 KiB total, 20 tail lines of at most 240 characters each.

Handshake checks protocol == 1, engine == "easyocr", device == "cuda" or
"cuda:<digits>" ("cudafake:0" is not CUDA and yields cpu_fallback_refused),
network == "offline_downloads_disabled" and numeric vram.budget_mib equal to
the configured budget; anything else is invalid_worker_response. The bridge
still treats the worker as trusted code, not as an untrusted sandbox.

Timeouts: default 45 s startup (ready line) and 30 s request. One request
deadline covers both writing the encoded request line (through a dedicated
writer thread, so a worker that stops reading stdin cannot block the caller)
and waiting for the response. Cancellation is polled during both phases. If
the pipe stays full, timeout is Timeout { phase: "request_write" } and cancel
is Cancelled; both kill and reap the child. A timeout, cancellation or
protocol failure kills and reaps the child; no automatic retry happens on any
path. A worker call is sequential: one in-flight request per OcrWorker. The same
live `OcrWorker` can serve consecutive requests: the deterministic bridge test
proves two successful calls on one child process, and the ignored GPU probe
runs six sequential `recognize` calls after a single spawn. Any bridge
error/cancel/timeout still poisons that instance; the next call returns
`worker_exited` without a retry or reload.

## Child process environment (scrubbed allowlist)

OcrWorker::spawn calls Command::env_clear() and then copies only an allowlist
from the parent environment (ASCII case-insensitive matching so Windows
names such as Path and SystemRoot are retained):

* Runtime essentials: SYSTEMROOT/SystemRoot, WINDIR, PATH, PATHEXT, TEMP, TMP,
  USERPROFILE, HOMEDRIVE, HOMEPATH, HOME, APPDATA, LOCALAPPDATA, PROGRAMDATA,
  COMSPEC, OS, NUMBER_OF_PROCESSORS, PROCESSOR_ARCHITECTURE, LD_LIBRARY_PATH,
  LANG, LC_ALL, LC_CTYPE, TZ, XDG_CACHE_HOME.
* GPU/torch selection knobs: CUDA_VISIBLE_DEVICES, CUDA_HOME, CUDA_PATH,
  CUDA_PATH_V* variants, CUDA_MODULE_LOADING, CUDNN_HOME, CUDNN_PATH,
  NVIDIA_VISIBLE_DEVICES, TORCH_HOME, TORCH_EXTENSIONS_DIR,
  PYTORCH_CUDA_ALLOC_CONF, HF_HUB_OFFLINE, TRANSFORMERS_OFFLINE.
* The bridge always appends PYTHONIOENCODING=utf-8 and PYTHONUTF8=1 itself.

Everything else is absent from the child, including provider API keys/tokens,
proxies with credentials, CARGO_*/RUSTUP_* variables, and Python import hooks:
PYTHONPATH, PYTHONSTARTUP, PYTHONHOME and PYTHONUSERBASE are neither copied nor
overridable by the parent. PYTHONNOUSERSITE is deliberately not set because
EasyOCR is installed in the user's site-packages on the measured machine;
user-site code is still loaded from the trusted local machine. This is not a
sandbox: the child has the same filesystem and OS network access as the user
and a sitecustomize/package in the user's Python environment can still run.

HR_LOCAL_OCR_PYTHON is read by the parent in OcrConfig::new before env_clear
to choose the interpreter executable (default "python"); it is not passed to
the child. Setting it to an attacker-controlled executable would run that
program with the user's privileges, so it is trusted configuration, not a
untrusted input. The real subprocess test sets process-level canary names
(HR_LOCAL_OCR_TEST_SECRET_CANARY, PYTHONPATH, PYTHONSTARTUP), starts the fake
worker with --dump-env, and observes only the allowlist plus the two Python
UTF-8 settings; PATH/SYSTEMROOT/TEMP/TMP are retained and no canary/secret
name appears. That test lives in `local_ocr_env.rs`, a single-test
integration target; process-level env mutation therefore cannot race another
test in the same process, and `local_ocr_bridge.rs` no longer mutates process
environment. Cargo's default parallel test execution is safe for both.

## CUDA-only and VRAM budget (fail closed)

Measured on this machine: RTX 4060 Laptop GPU, 8187.5 MiB total, 7106.0 MiB
reported free by torch.cuda.mem_get_info before load. Python 3.14.4,
torch 2.14.0.dev20260613+cu126 (the locally installed build; the rote note said
2.12, so record the actual string), CUDA runtime 12.6, EasyOCR 1.7.2,
cached detector craft_mlt_25k.pth and recognizer zh_sim_g2.pth under
~/.EasyOCR/model.

The worker is CUDA-only:

* torch.cuda.is_available() false -> cuda_unavailable, exit 2. It never calls
  EasyOCR(gpu=False) and never retries on CPU. Evidence: hiding CUDA with
  CUDA_VISIBLE_DEVICES=-1 returns exit 2 in gpu-refusals-...json.
* EasyOCR Reader is created with gpu=True and download_enabled=False. After
  load the worker asserts reader.device == "cuda" and that every detector and
  recognizer parameter is on CUDA; otherwise cpu_fallback_refused.
* The runtime is not given a CPU fallback branch, and a CUDA OOM is never
  caught and retried. OOM becomes cuda_oom (startup exit 6; in-flight refused
  then exit 6). Other errors become typed refusals, not empty-text success.

Budget defaults to 1024 MiB and is declared in ready.vram.budget_mib.

* Preflight: free VRAM must be >= the declared budget; otherwise
  vram_insufficient before loading any model (exit 3). A budget above free
  memory is refused.
* Hard cap: torch.cuda.set_per_process_memory_fraction(budget_bytes/total, device)
  is set after CUDA init and before importing/loading models. This makes the
  CUDA caching allocator raise OutOfMemoryError instead of growing past the
  budget. Small budgets 64 MiB (OOM during model load) and 256 MiB (OOM at
  inference, after the model loaded) were exercised with the real worker and
  recorded in gpu-refusals-2026-12-29.json.
* Post-checks: after load and after each inference, allocated/reserved/peak
  must not exceed budget + 0.05 MiB tolerance, else vram_budget_exceeded.
  The bridge also rejects a success line that reports memory above budget.
* The 1024 MiB default is a margin over the measured peak (~401 MiB allocated,
  ~436 MiB reserved, and ~460 MiB drop in torch-reported free VRAM including
  context). It is a per-process torch allocator budget, not an OS GPU
  partition or a cross-process scheduler: other GPU users can still change
  free memory after preflight, and a different torch/model version may need
  a different budget. The worker refuses; it does not shrink or downgrade.

## Explicit cloud fallback after local failure

There is no hidden network fallback in the worker or the bridge and no
automatic CPU retry. After a typed local failure (resource refusal, expiry,
timeout, worker_exited, ...) the program emits a separate scoped signal:

    {"kind":"ocr.failed","operator":"local_ocr.easyocr","code":"cuda_oom",
     "message":"...","generation":5,"expires_at_ms":...,"cpu_fallback":false,
     "fallback":"explicit_cloud_only"}

A separately registered LLM Trigger must subscribe to source Signal
"ocr.failed" to route it. The test registers that fallback explicitly: the
ScriptedTransport records exactly one request, whose prompt contains the
typed code and no input_image/image_url/base64/raw pixels. If no fallback
Trigger is configured, the signal arrives at zero subscribers (delivered 0)
and no transport request is made; no text is fabricated. A successful local
OCR makes zero cloud requests.

Limits: the fallback is an explicit text escalation of the structured local
failure through the real Host/Trigger path and an offline ScriptedTransport,
not a live provider call. It does not send the changed frame to a cloud vision
model; adding that would be an explicit cloud image route with its own grant
and is left to the transport work. Real-account, billing and latency claims
are out of scope (no paid API was called).

## Semantics verification matrix

Run (deterministic, no GPU):

    cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --test local_ocr_bridge
    cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --test local_ocr_env
    cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --test local_ocr_operator
    cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --lib local_ocr

Observed on 2026-12-30 after the warm-reuse evaluation, using Cargo's normal
default parallel test threads (no --test-threads flag): local_ocr_bridge 7
passed, 0 failed (about 1.1-1.3 s); local_ocr_env 1 passed, 0 failed (0.10-0.11 s);
local_ocr_operator 8 passed, 0 failed, 2 ignored (0.50-1.30 s; the ignored ones
are the real-GPU operator tests below); local_ocr lib unit tests 4 passed.
Total deterministic: 20 passed, 0 failed, 2 ignored. `local_ocr_warm_gpu` is a
separate ignored target: 0 passed, 1 ignored by default, and 1 passed, 0
failed when explicitly run with --ignored (6-17 s observed per run). Running the whole
bridge/env pair with --test-threads=1 is no longer required; only the three
ignored real-GPU tests use --test-threads=1 so CUDA model loads do not overlap.
The operator tests drive the real Host,
RecordingDevice synthetic changed frames, ProgramCtx change_frame/signal and
a real child process (the fake worker) over the same JSON protocol; the
bridge tests drive OcrWorker directly with the fake worker's test-only hooks
(start marker, anomalies including anomaly-after N, append-only lifecycle log,
oversize line, hang/no-read modes); the env test spawns the fake worker with
--dump-env after setting process-level canaries. The lifecycle log records one
ready event per child and one request event per fully validated request.
The fake advertises engine "easyocr" with engine_version "fixture-fake" so
the bridge's engine/strict ready checks are exercised; it never loads torch
or a GPU.

| Scenario | What is exercised | Test | Observed |
| --- | --- | --- | --- |
| Happy path | real change detection -> ctx.change_frame -> subprocess worker -> ctx.signal -> Signal LLM/program listener | local_ocr_result_reaches_signal_listener_with_structured_scope | delivered 1; listener got exactly the 7-field payload; generation == emitted frame_seq; no pixels/base64/path/data; 0 cloud requests |
| Slow reply / evidence expiry | worker takes 250 ms real time; host clock moves 350 ms past a 300 ms frame validity while still in flight | slow_ocr_reply_is_refused_when_change_evidence_expires | worker returned text; ctx.signal delivered 0; intent.refused op=signal reason=stale_frame_evidence; listener fires 0; no retry |
| Generation expiry | OCR in flight; device pushes a new Scene event (epoch+1, generation+) | ocr_result_from_a_superseded_scene_generation_is_refused | old result computed; Host generation gate refuses commit (delivered 0, stale_frame_evidence); listener fires 0 |
| Mid-flight revoke | revoke Rights::SIGNAL after change_frame read, before OCR returns | revoking_signal_mid_flight_blocks_the_ocr_result_at_commit | RUN still permitted; result signal delivered 0; listener fires 0 |
| High-priority cancel (real in-flight sleep) | the fake worker sleeps 5 s only after ready + reading the recognize request; it writes a start marker containing its PID immediately before the sleep. The test waits for stage 1, worker_ready and that marker, checks the PID is alive and the 5 s sleep still pending, then emits the control event (manager LLM priority 250 System ring runs scripted "revoke T1 run"; ordered peer also fired) | high_priority_management_cancels_the_slow_ocr_worker_while_an_ordered_peer_commits | marker request_id/generation matched the emitted frame, delay_ms=5000, stage still 1 (inside recognize), worker_ready.device=cuda:0, cancel_phase was None before delivery and Some("recognize") after; worker PID alive before cancel, absent after; control-to-settle observed 28.5 ms (<2 s assertion vs 5 s sleep); peer click 41 Success; OCR round ProgramCancelled + RoundAborted; no OCR signal/result; listener 0 |
| Explicit cloud fallback | local worker refuses with cuda_oom; explicit ocr.failed subscribed by LLM Trigger using ScriptedTransport; then repeat without fallback | local_ocr_failure_escalates_explicitly_to_a_cloud_fallback_only_when_configured | with fallback: delivered 1, exactly 1 recorded request containing cuda_oom/cpu_fallback:false/explicit_cloud_only, no image bytes; without fallback: delivered 0, 0 requests, no result |
| Expiry before dispatch | bridge receives expires_at_ms already in the past | bridge_pre_rejects_expired_requests_before_touching_the_worker | Expired(expired_before_dispatch); no inference |
| Startup refusals | fake worker emits cuda_unavailable, vram_insufficient, vram_budget_exceeded, cuda_oom, model_missing | bridge_maps_explicit_startup_refusals_to_typed_errors | each mapped to its typed code; resource classification true for the four resource codes. The test asserts mapping, not an observable retry count; the no-retry property here is from code review: spawn invokes the interpreter once and recognize has no retry branch. |
| Child env scrubbed | single-test local_ocr_env target: parent test process sets a secret canary plus PYTHONPATH and PYTHONSTARTUP; fake worker dumps the actual child env names before ready | worker_child_environment_is_scrubbed_in_the_real_subprocess | canary, PYTHONPATH, PYTHONSTARTUP, PYTHONHOME, PYTHONUSERBASE, known API-key/proxy names, CARGO_MANIFEST_DIR absent; PATH, Windows SYSTEMROOT/TEMP/TMP and bridge's PYTHONIOENCODING/PYTHONUTF8 present. Runs in its own process with no concurrent test, including under the default parallel command. |
| Bad ready lines | fake worker tampers only the ready line (--bad-ready) | bridge_rejects_inconsistent_or_non_cuda_ready_lines_and_reaps_the_child | budget / engine / network / protocol / missing-vram -> invalid_worker_response; device "cudafake:0" -> cpu_fallback_refused; child reaped |
| Bad result lines (12 anomalies) | fake worker tampers only the ok result (--anomaly) | bridge_rejects_malformed_or_inconsistent_results_and_poisons_the_worker | invalid_json, unknown_status, wrong_generation, wrong_request_id, wrong_expires, confidence 1.5, three-point bbox, peak memory over budget, reserved memory over budget, NaN confidence token (rejected as non-JSON), region text of 2049 chars, 257 regions all -> invalid_worker_response; next recognize on same instance -> worker_exited |
| Mid-request crash | fake worker writes a stderr marker and exits 7 after reading the request | bridge_reports_nonzero_worker_exit_and_bounded_stderr_tail | WorkerExited { code: Some(7), stderr_tail contains the marker and is bounded }; next call worker_exited |
| Oversized response line | max_response_bytes=1024, fake emits a 5000-byte unterminated line and stops reading | bridge_rejects_an_oversized_unterminated_response_line_while_reading | rejected as invalid_worker_response naming max_response_bytes 1024 in <2 s (15 s request timeout untouched); next call worker_exited |
| Stalled stdin write | fake worker --mode no-read; 1024x1024 RGBA8 request (~5.6 MiB line) blocks the pipe; first request_timeout 250 ms, then a 10 s timeout with cancel set at 150 ms | bridge_bounds_a_stalled_worker_stdin_write_by_timeout_and_cancel | timeout is Timeout { phase: "request_write", timeout_ms: 250 } and cancel returns Cancelled before the 10 s deadline; both <2 s; next call worker_exited |
| Hanging worker response wait | fake worker --mode hang: emits ready, reads and validates the recognize request, then sleeps 30 s without answering. Case 1: request_timeout 250 ms. Case 2: 10 s timeout with cancel set at 150 ms | bridge_bounds_a_hanging_worker_recognize_wait_by_timeout_and_cancel | timeout is Timeout { phase: "recognize", timeout_ms: 250 }, returned after >=200 ms and <2 s; cancel returns Cancelled after >=100 ms and <2 s; both leave the worker poisoned and the next recognize returns worker_exited |
| Warm reuse (deterministic) | one fake worker with --lifecycle-log; two consecutive recognizes on one OcrWorker (64x48 then 80x40, ids warm-1/warm-2), then a pre-dispatch cancel; second worker: two successes followed by a third invalid_json response (--anomaly-after 3) | bridge_reuses_one_worker_for_consecutive_recognitions_and_keeps_poison_semantics | both responses Recognized with matching id/generation/text and 2 regions; lifecycle log has exactly one ready event per child, one request per validated call and the same PID for every event; cancel -> Cancelled, malformed third -> invalid_worker_response; next call after either -> worker_exited with no new ready/request event (no retry, respawn or reload) |
| Real GPU happy path | real EasyOCR CUDA child over real ProgramCtx on synthetic 960x540 changed frame | real_gpu_ocr_delivers_structured_result_for_synthetic_change_frame (ignored) | passed; 5/5 expected lines exactly; payload 7 fields; generation/expiry echo; budget 1024; 0 cloud calls |
| Real GPU refusal | real worker with 64 MiB budget and 1,000,000 MiB budget through the Rust bridge | real_gpu_worker_refuses_oom_and_insufficient_vram_explicitly_without_cpu_fallback (ignored) | cuda_oom (contains "out of memory") and vram_insufficient; both resource refusals; process reaped |
| Real GPU warm reuse | 1 OcrWorker::spawn + 6 sequential recognize calls on the same handle over real CUDA EasyOCR, synthetic 960x540 UI only | real_gpu_one_worker_serves_six_sequential_recognitions_without_restart (ignored) | release build passed 1/1 (6-17 s observed across runs): load_ms 1886.81, spawn_wall_ms 6531.12; first wall 469.566 ms, warm walls 201.621/178.108/188.388/183.534/187.861 ms (p50 187.861); worker inference 178.292/159.494/167.649/164.133/166.752 ms; 6/6 exact 5 lines, 5 regions; warm peak allocated 400.96-400.99 MiB, reserved 436.0, allocated 110.96, torch free 6646.0; one instance, no respawn |

The two ignored real-GPU operator tests passed twice consecutively on 2026-12-29 after the
healthy-path fixture validity was set to 60 s (see cold-start note below), and
passed again on 2026-12-30 after the scrubbed-child-environment revision (2
passed, 0 failed, 37.87 s) and again after the task-18 fake-only hooks polish
(2 passed, 0 failed, 25.81 s):

    cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --test local_ocr_operator -- --ignored --test-threads=1

The separate warm-reuse ignored test is run with the optimized test build (the
committed evidence below is one such run; without --release it also passes but
debug base64/JSON overhead adds roughly 0.1 s to each recognize call):

    $env:HR_LOCAL_OCR_WARM_EVIDENCE_OUT = "tools/local_ocr/evidence/gpu-warm-reuse-2026-12-30.json"
    cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --release --test local_ocr_warm_gpu -- --ignored --test-threads=1 --nocapture

### Cold-start observation that shaped the test

During development, an 8 s wall-clock validity produced expired_before_dispatch
on a busy run even though the worker's own load_ms (measured after Python/torch
imports) was about 1.6 s: spawning Python, importing torch/EasyOCR and loading
models took more than the 8 s budget from spawn start. That is a real operator
constraint, not a correctness bug: an expired request is refused, never used.
The healthy-path GPU test uses a 60 s validity and matching host max_age so
scheduling stalls do not masquerade as OCR success. A production deployment
should keep a warm/persistent worker or raise the validity only within the
route's real age policy. The protocol and OcrWorker support multiple sequential
requests per worker process (see warm-reuse evidence below); the test program
still spawns one per round for clarity.

## Real-GPU evidence (raw JSON)

Commands:

    python tools/local_ocr/ocr_worker.py --self-test --runs 6 --vram-budget-mib 1024
    # refusal probes are the same self-test with --vram-budget-mib 64 / 256 / 100000
    # and with CUDA_VISIBLE_DEVICES=-1; recorded in tools/local_ocr/evidence/

Evidence file gpu-easyocr-2026-12-29.json (generated 2026-12-29T15:43:28Z):

* Environment: Windows-11-10.0.26200-SP0, Python 3.14.4, torch
  2.14.0.dev20260613+cu126, easyocr 1.7.2, CUDA runtime 12.6, device
  "NVIDIA GeForce RTX 4060 Laptop GPU".
* Worker after load: allocated 102.84 MiB, reserved 148.0 MiB,
  free_mib_before_load 7106.0, total_mib 8187.5, load_ms 1478.49.
* Six runs on the synthetic 960x540 UI, in-process after one model load:
  wall ms = 368.29 (first run), then 147.58, 154.303, 152.847, 158.52, 155.441.
  Warm P50 = 154.303 ms, warm max = 158.52 ms. inference_ms within ~1 ms of
  wall. This excludes Python startup, torch import and model load (and the
  earlier cold-start observation above).
* Peak memory per run: allocated peak max 400.99 MiB, reserved 436.0 MiB,
  torch-reported free VRAM 6646.0 MiB during inference (i.e. ~460 MiB below
  the 7106.0 MiB pre-load reading, including CUDA context/cache).
* Accuracy: all 6 runs produced exactly the five ground-truth strings
  ["Account Settings","Display name: Alice Example","Save Changes",
  "Progress 87%","保存更改"]; min per-run character accuracy 1.0 on this
  synthetic fixture. Confidences in run order: 0.7285, 0.7767, 0.7956,
  0.9292, 0.9705. This is a tiny synthetic sanity set, not a general OCR
  accuracy claim.
* Refusal evidence gpu-refusals-2026-12-29.json: budget 64 MiB -> exit 6,
  code cuda_oom (phase model_load, ~11.7 s including process startup);
  256 MiB -> exit 6, cuda_oom (phase inference, ~7.1 s); 100000 MiB -> exit 3,
  vram_insufficient (free 7106.0 MiB below budget, ~11.4 s);
  CUDA_VISIBLE_DEVICES=-1 -> exit 2, cuda_unavailable ("CPU OCR fallback is
  not permitted", ~2.3 s).

## Warm-reuse evidence through the Rust OcrWorker (real GPU)

The canonical `--self-test` above measures `OcrSession.recognize_raw` inside
one Python process; it does not exercise the Rust bridge. The ignored test
`real_gpu_one_worker_serves_six_sequential_recognitions_without_restart` fills
that gap: it calls `OcrWorker::spawn` once, then `OcrWorker::recognize` six
times sequentially on the same live handle, with the synthetic 960x540 UI frame.
Evidence `gpu-warm-reuse-2026-12-30.json` (generated 2026-12-30T06:35:13Z,
`build_profile: release`) records:

* Environment: Windows-11-10.0.26200-SP0, Python 3.14.4, torch
  2.14.0.dev20260613+cu126, easyocr 1.7.2, CUDA runtime 12.6, device
  "NVIDIA GeForce RTX 4060 Laptop GPU"; 1024 MiB budget; cached ch_sim/en models
  under `~/.EasyOCR/model`. The fixture is drawn by make_fixture.py in a temp
  directory, read into memory and the temp directory deleted.
* Cold spawn: `spawn_wall_ms` 6531.12 from `Command::spawn` through ready; the
  ready line reports `load_ms` 1886.81 (model load only), after-load allocated
  102.84 / reserved 148.0 MiB, `free_mib_before_load` 7106.0 MiB, total 8187.5.
* Six sequential calls on that one worker (ids warm-0..warm-5, generations 1..6;
  every request id/generation/expiry echo matched): wall_ms = 469.566 (first),
  then 201.621, 178.108, 188.388, 183.534, 187.861. Warm p50 = 187.861 ms,
  mean = 187.902, min/max = 178.108/201.621. Worker `inference_ms` = 451.173
  (first), then 178.292, 159.494, 167.649, 164.133, 166.752; warm p50 =
  166.752 ms, min/max = 159.494/178.292. `wall_ms` wraps the whole
  `OcrWorker::recognize` (base64/JSON encode, pipe round trip, worker inference
  and response decode); `inference_ms` is reader.readtext + CUDA synchronize in
  the worker.
* Run-to-run context: an earlier release run gave warm wall p50 167.093 ms
  (range 166.379-193.097) and warm inference p50 150.840 ms (range
  146.067-175.572); the first debug-build run gave warm wall p50 284.460 ms and
  warm inference p50 145.566 ms (same memory values). Expected warm worker
  inference is therefore roughly 0.15-0.18 s and full `OcrWorker::recognize`
  took 0.17-0.20 s in these release runs; the debug test build adds about 0.10 s
  of bridge/JSON/base64 work. These are observations, not a latency guarantee.
* Correctness: 6/6 calls returned exactly the five ground-truth strings;
  region_count 5 on every call; all_exact true. The test also checks confidence
  in [0,1] and four bbox points inside 960x540 for every region.
* Memory: warm runs 1-5 peak_allocated_mib 400.96-400.99 (first run 392.86),
  reserved_mib 436.0, allocated_mib 110.96 and torch-reported free_mib 6646.0;
  all identical across the warm calls. No upward drift was observed over these
  five warm calls. This is a short single-process stability observation, not a
  memory-leak proof.
* Restart: the test holds one `OcrWorker` and calls recognize six times without
  dropping/spawning between them (`spawn_count: 1`, `respawn_between_requests:
  false` by construction). The real worker protocol has no PID/restart counter;
  the deterministic lifecycle-log test is the independent observation that one
  child PID announced ready once and served two consecutive successful calls.

## Known limitations and non-claims

* Not a full Untrusted/Managed sandbox or attested worker: the Python child
  runs with the user's privileges and is started by trusted program code. The
  Managed/sandbox path was inspected but not used; do not run unreviewed
  workers. The worker is a reviewed local component, not a security boundary.
  The child environment is scrubbed to the allowlist described above (no
  provider API keys/tokens/proxies or PYTHONPATH/PYTHONSTARTUP/PYTHONHOME),
  which narrows secret and import-hook exposure but does not isolate the
  filesystem, network or same-user Python site-packages. HR_LOCAL_OCR_PYTHON
  can select an arbitrary interpreter executable and is trusted config.
  OS-level network blocking was not implemented; offline behavior relies on
  the reviewed worker code (EasyOCR download disabled) and the fake worker.
* No Host scheduling, triggers.rs, contract or authorization code was changed.
  The shared semantics are checked by the real Host tests above; no automatic
  installation into an existing product config, no new public Trigger config
  field. The in-process Program is a test fixture, not a shipped preset.
* The OCR Program fixture still spawns one worker per Program round. The
  bridge and worker can serve sequential requests on one process (deterministic
  test and optional GPU probe above), but no warm pool, idle TTL/reaping or
  reuse was integrated into the Host/Trigger/program lifecycle; no batching,
  multiple in-flight requests per child or CPU/GPU utilization scheduler was
  added. Cold spawn through ready took 6.5-11.9 s in this round's debug/release
  runs (worker load_ms 1.6-2.1 s inside that), so a per-round spawn pays it
  every time; the GPU happy-path passes with a 60 s validity for this reason.
* Warm-reuse evidence covers one Windows 11 machine, an RTX 4060 Laptop GPU,
  this exact Python/torch/EasyOCR build, 1024 MiB budget, one worker, one
  sequential single-flight caller and one synthetic 960x540 frame repeated six
  times in a short run. Long-running/thermal memory behavior, varying frames,
  multiple workers, other GPUs/models and reuse inside a real Program round
  were not tested. In the real-GPU test, "no restart" is by test construction;
  the same-PID/one-ready proof uses the fake lifecycle log. The deterministic
  reuse test covers two consecutive successes per child, then a pre-dispatch
  cancel (first child) or a malformed third response (second child); in-flight
  timeout/cancel and the other malformed results are covered by separate tests
  on a fresh worker, not after a long warm sequence.
* The VRAM cap is enforced by the torch caching allocator for this worker
  process only. It is not an OS-level GPU partition and does not reserve
  memory against other processes; preflight free-space is a conservative
  check. Peak/reserved figures include torch allocator memory, while
  mem_get_info baseline also reflects the desktop/other GPU users.
* The result's "generation" is the frame sequence token echoed from dispatch.
  Worker/bridge expiry uses wall-clock epoch milliseconds; a system clock
  rollback could extend that window, so the Host's separate evidence deadline
  remains the authority for whether a signal may commit. The Host separately
  enforces its own scene generation and absolute evidence
  deadline; the tests prove those Host refusals. Within one unchanged scene,
  a newer changed frame is not automatically a stale condition at the Host
  signal gate: change_watch's per-trigger scheduling (max_inflight=1 ordered
  in this fixture) keeps rounds sequential, and consumers must still check
  the generation/expires_at fields for their own currency policy. No
  cross-round monotonic consumer guard was added here.
* Cloud fallback is an explicitly registered Signal-triggered LLM path with a
  ScriptedTransport and text-only structured failure. No live provider was
  called; no image fallback to a cloud vision route was built; token usage
  and provider compatibility were not measured. The ocr.failed message is
  worker diagnostic text, not a sanitized model result: it may include a
  provider/library error string or stderr excerpt (no pixels or base64 are
  added by the program). OcrError::message() can include the bounded stderr
  tail; the test program removes control characters and truncates message to
  240 chars before the explicit fallback prompt. Consumers should treat it
  as untrusted diagnostic text and never echo credentials into it.
* Tested only on this Windows 11 x86_64 machine with the exact Python/torch/
  EasyOCR build above and cached ch_sim/en models. Linux/macOS, other model
  sets, quantized/ONNX alternatives, real UI fonts/DPI, small text, dark mode,
  secure/private windows and adversarial images are untested. The fixture is
  synthetic and uses Windows Segoe UI + Microsoft YaHei; other OSes need a
  CJK/latin font fallback to regenerate it.
* No paid API, real account, private screenshot or credential is used or
  stored. Model paths in committed evidence are displayed as ~/.EasyOCR/model.

## Rollback

The base feature is additive: reverting the branch removes tools/local_ocr,
kernel/src/local_ocr.rs, the local_ocr module declaration in lib.rs, the
integration tests and these docs. This warm-reuse evaluation commit is
additive too: reverting it removes the new warm GPU test and evidence, the
optional fake hooks, the deterministic bridge test and these notes; no
production Rust or worker protocol code changed. Existing Host tests (for example
change_watch's priority_management_edits_and_interrupts_a_watcher_while_an_ordered_peer_commits)
were re-run unaffected.
