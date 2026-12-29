# Local OCR operator (CUDA-only) and shared change-watch semantics

**Status: additive prototype, verified through the public Host/ProgramCtx API and an independent bridge. No Host scheduling, Trigger contract or authorization code was changed.**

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
| [make_fixture.py](../tools/local_ocr/make_fixture.py) | Draws the deterministic 960x540 synthetic UI screenshot (5 known lines, one Chinese) with Pillow. Not a user capture. |
| [local_ocr.rs](../kernel/src/local_ocr.rs) | Independent Rust bridge: spawn, handshake, strict schema validation, expiry checks, child kill on cancel/timeout, typed errors. Additive `pub mod local_ocr;` in lib.rs only. |
| [local_ocr_operator.rs](../kernel/tests/local_ocr_operator.rs) | Real Host + in-process Program tests for the shared semantics; two ignored real-GPU tests. |
| [gpu-easyocr-2026-12-29.json](../tools/local_ocr/evidence/gpu-easyocr-2026-12-29.json) | Raw six-run real-GPU self-test evidence. |
| [gpu-refusals-2026-12-29.json](../tools/local_ocr/evidence/gpu-refusals-2026-12-29.json) | Raw real-worker refusals for tiny budgets, oversized budget and hidden CUDA. |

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
response <= 4 MiB, <= 256 regions, <= 2048 chars per region; unknown or
non-finite numbers, mismatched echoes and memory above the configured budget
are invalid_worker_response. Default timeouts: 45 s startup, 30 s request.
A timeout, cancellation or protocol failure kills and reaps the child; no
automatic retry happens on any path. A worker call is sequential: one
in-flight request per OcrWorker.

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

    cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --test local_ocr_operator -- --test-threads=1

Observed: 8 passed, 0 failed, 2 ignored (the ignored ones are the real-GPU
tests below). All deterministic tests drive the real Host, RecordingDevice
synthetic changed frames, ProgramCtx change_frame/signal and a real child
process (the fake worker) over the same JSON protocol.

| Scenario | What is exercised | Test | Observed |
| --- | --- | --- | --- |
| Happy path | real change detection -> ctx.change_frame -> subprocess worker -> ctx.signal -> Signal LLM/program listener | local_ocr_result_reaches_signal_listener_with_structured_scope | delivered 1; listener got exactly the 7-field payload; generation == emitted frame_seq; no pixels/base64/path/data; 0 cloud requests |
| Slow reply / evidence expiry | worker takes 250 ms real time; host clock moves 350 ms past a 300 ms frame validity while still in flight | slow_ocr_reply_is_refused_when_change_evidence_expires | worker returned text; ctx.signal delivered 0; intent.refused op=signal reason=stale_frame_evidence; listener fires 0; no retry |
| Generation expiry | OCR in flight; device pushes a new Scene event (epoch+1, generation+) | ocr_result_from_a_superseded_scene_generation_is_refused | old result computed; Host generation gate refuses commit (delivered 0, stale_frame_evidence); listener fires 0 |
| Mid-flight revoke | revoke Rights::SIGNAL after change_frame read, before OCR returns | revoking_signal_mid_flight_blocks_the_ocr_result_at_commit | RUN still permitted; result signal delivered 0; listener fires 0 |
| High-priority cancel | manager LLM Trigger at priority 250 on System ring runs scripted "revoke T1 run" while a slow OCR Program and an ordered peer Program are emitted from the same control event | high_priority_management_cancels_the_slow_ocr_worker_while_an_ordered_peer_commits | TriggerFired order [manager, peer]; peer click 41 committed Success; OCR round gets ProgramCancelled and RoundAborted; 5 s sleeping fake worker killed by bridge and program settled in <2 s; no OCR signal/result; listener 0 |
| Explicit cloud fallback | local worker refuses with cuda_oom; explicit ocr.failed subscribed by LLM Trigger using ScriptedTransport; then repeat without fallback | local_ocr_failure_escalates_explicitly_to_a_cloud_fallback_only_when_configured | with fallback: delivered 1, exactly 1 recorded request containing cuda_oom/cpu_fallback:false/explicit_cloud_only, no image bytes; without fallback: delivered 0, 0 requests, no result |
| Expiry before dispatch | bridge receives expires_at_ms already in the past | bridge_pre_rejects_expired_requests_before_touching_the_worker | Expired(expired_before_dispatch); no inference |
| Startup refusals | fake worker emits cuda_unavailable, vram_insufficient, vram_budget_exceeded, cuda_oom, model_missing | bridge_maps_explicit_startup_refusals_without_silent_cpu_retry | each mapped to its typed code; resource classification true for the four resource codes; no CPU retry |
| Real GPU happy path | real EasyOCR CUDA child over real ProgramCtx on synthetic 960x540 changed frame | real_gpu_ocr_delivers_structured_result_for_synthetic_change_frame (ignored) | passed; 5/5 expected lines exactly; payload 7 fields; generation/expiry echo; budget 1024; 0 cloud calls |
| Real GPU refusal | real worker with 64 MiB budget and 1,000,000 MiB budget through the Rust bridge | real_gpu_worker_refuses_oom_and_insufficient_vram_explicitly_without_cpu_fallback (ignored) | cuda_oom (contains "out of memory") and vram_insufficient; both resource refusals; process reaped |

The ignored real-GPU tests passed twice consecutively after the healthy-path
fixture validity was set to 60 s (see cold-start note below):

    cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --test local_ocr_operator -- --ignored --test-threads=1

### Cold-start observation that shaped the test

During development, an 8 s wall-clock validity produced expired_before_dispatch
on a busy run even though the worker's own load_ms (measured after Python/torch
imports) was about 1.6 s: spawning Python, importing torch/EasyOCR and loading
models took more than the 8 s budget from spawn start. That is a real operator
constraint, not a correctness bug: an expired request is refused, never used.
The healthy-path GPU test uses a 60 s validity and matching host max_age so
scheduling stalls do not masquerade as OCR success. A production deployment
should keep a warm/persistent worker or raise the validity only within the
route's real age policy. The protocol already supports multiple requests per
worker process; the test program currently spawns one per round for clarity.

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

## Known limitations and non-claims

* Not a full Untrusted/Managed sandbox or attested worker: the Python child
  runs with the user's privileges and is started by trusted program code. The
  Managed/sandbox path was inspected but not used; do not run unreviewed
  workers. The worker is a reviewed local component, not a security boundary.
* No Host scheduling, triggers.rs, contract or authorization code was changed.
  The shared semantics are checked by the real Host tests above; no automatic
  installation into an existing product config, no new public Trigger config
  field. The in-process Program is a test fixture, not a shipped preset.
* One OCR worker is spawned per Program round in the test program. There is
  no warm pool, batching, multiple in-flight requests per child, or CPU/GPU
  utilization scheduler. Cold import/load adds seconds; the evidence warm
  numbers exclude that; the GPU happy-path passes with a 60 s validity.
* The VRAM cap is enforced by the torch caching allocator for this worker
  process only. It is not an OS-level GPU partition and does not reserve
  memory against other processes; preflight free-space is a conservative
  check. Peak/reserved figures include torch allocator memory, while
  mem_get_info baseline also reflects the desktop/other GPU users.
* The result's "generation" is the frame sequence token echoed from dispatch.
  The Host separately enforces its own scene generation and absolute evidence
  deadline; the tests prove those Host refusals. Within one unchanged scene,
  a newer changed frame is not automatically a stale condition at the Host
  signal gate: change_watch's per-trigger scheduling (max_inflight=1 ordered
  in this fixture) keeps rounds sequential, and consumers must still check
  the generation/expires_at fields for their own currency policy. No
  cross-round monotonic consumer guard was added here.
* Cloud fallback is an explicitly registered Signal-triggered LLM path with a
  ScriptedTransport and text-only structured failure. No live provider was
  called; no image fallback to a cloud vision route was built; token usage
  and provider compatibility were not measured.
* Tested only on this Windows 11 x86_64 machine with the exact Python/torch/
  EasyOCR build above and cached ch_sim/en models. Linux/macOS, other model
  sets, quantized/ONNX alternatives, real UI fonts/DPI, small text, dark mode,
  secure/private windows and adversarial images are untested. The fixture is
  synthetic and uses Windows Segoe UI + Microsoft YaHei; other OSes need a
  CJK/latin font fallback to regenerate it.
* No paid API, real account, private screenshot or credential is used or
  stored. Model paths in committed evidence are displayed as ~/.EasyOCR/model.

## Rollback

The change is additive: revert the commit removes tools/local_ocr,
kernel/src/local_ocr.rs, the local_ocr module declaration in lib.rs, the new
integration test and these docs. Existing Host tests (for example
change_watch's priority_management_edits_and_interrupts_a_watcher_while_an_ordered_peer_commits)
were re-run unaffected.
