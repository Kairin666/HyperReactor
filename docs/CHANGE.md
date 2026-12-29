# Change-driven local capture (P07 / G-18)

This document specifies the local change watcher added for `source.kind = "frame_change"`. It is
host implementation policy on top of the contract fields generated in [CONTRACT.md](CONTRACT.md); it
does not add a fixed model FPS field. Local sampling happens only while a valid, live frame_change
Trigger exists, and only a `ChangeDecision::Emit` can start a model or program round.

## Contract surface

- `source.kind = "frame_change"` is valid only for `target.kind = llm` or `program`. A pure `macro`
  target is refused (`source.frame_change.target_kind`), as is a missing, zero, or foreign feed.
- `source.frame_change = { feed, settle_ms, max_wait_ms, cooldown_ms, noise_filter }`:
  `feed` is a positive uint referencing this Trigger's own `capture.feeds[*].id`; `settle_ms` defaults
  150 and is 0..=5000; `max_wait_ms` defaults 600 and is 1..=10000; `cooldown_ms` defaults 100 and is
  0..=60000; `noise_filter` is `off | standard | strict`, default `standard`.
- A `frame_change` object on another source kind is refused. `capture.feeds` still uses the existing
  feed/ROI/window schema; there is no second ROI mechanism. The watcher reuses the feed ROI and scale.
- Host-local resource bounds are top-level `capture.change.*` in the host configuration (not Trigger
  leaves and not a model cadence): `enabled` (default true), `sample_ms` (50, 1..=10000), `timeout_ms`
  (500, 1..=60000), `max_watchers` (16, 1..=256), `max_frame_bytes` (8388608: maximum decoded raw RGBA bytes per reply, and also the maximum compressed wire bytes accepted before decode).
  The host loads these settings from the checked file before startup. Omitted fields keep
  their defaults. Invalid budgets fail configuration validation, even when sampling is disabled.
  See [CONFIG.md](CONFIG.md).

## Detector algorithm (implementation policy, versioned)

`kernel/src/change.rs` is pure and has no clock, device or host dependency. Its identity is
`ALGORITHM_NAME = "hr-change-tile-v1"`, `ALGORITHM_VERSION = 1`; every `frame.change` bus event carries
both. The constants below are host policy, not contract guarantees. Changing them requires a version
bump and new evidence.

| noise_filter | RGB max-channel threshold | changed pixels per 16x16 tile | whole-frame changed pixels |
|---|---:|---:|---:|
| off | 1 | 1 | 1 |
| standard | 24 | 4 | 24 |
| strict | 48 | 8 | 96 |

RGB channels are compared against the baseline; alpha is ignored. Pixels below the channel threshold are
noise. A frame is significant only when the whole-frame floor and at least one dirty tile pass. Dirty
tiles are connected (8-neighbour); each connected hot component becomes one pixel-space bounding box.
At most eight boxes are returned; overflow boxes are unioned into the last summary box. This is one
merged `Emit` per Trigger, never one round per hotspot.

`observe(detector, frame, now_us, cursor_mask)` accepts an optional pixel-space cursor rectangle whose
pixels are excluded entirely. The host watcher currently passes `None`; standard/strict area floors
suppress small cursor noise, while off leaves any real change visible. The pure API supports an explicit
mask for a host that knows the pointer geometry.

State machine ([`ChangeDecision`]):

- First observation of an epoch is the baseline (`None`); static observations stay `None`.
- Below-threshold pixels return `Noise` and never start a round. Returning to the baseline cancels a
  pending change (A -> B -> A); short periodic flicker that returns to the baseline never settles and
  never reaches max-wait because its pending state is cancelled on each return.
- A significant changed frame starts `Pending { since, last_change }`. Motion that significantly changes
  again refreshes `last_change` (scroll and animation stay pending). A static observation does not refresh it.
- After `settle_ms` stable microseconds, the first observation past the window emits exactly once with
  `reason = settled, settled = true, forced = false` and the merged boxes, unless cooldown or max-wait applies.
- If significant change continues to `max_wait_ms` from the first change, one `Emit` is forced with
  `reason = max_wait, settled = false, forced = true`. After emission the baseline becomes the emitted
  frame; subsequent static frames are quiet. A continuing animation can start a new pending cycle after
  cooldown; the round itself is never periodic by timer.
- Emission sets `cooldown_until = now + cooldown_ms`. Changes observed inside cooldown remain one pending
  candidate (latest frame/boxes), are not dropped, and emit as soon as cooldown expires if settle/max-wait
  is satisfied. A cooldown may therefore delay a forced emission but cannot lose it.
- The **first** scene observation after host startup resets the watcher baseline. By itself it
  creates no anchor or startup round. An explicit anchor requested before discovery survives
  this reset. Later epoch/navigation/identity changes arm a fresh-epoch anchor.
- A scene epoch change resets the baseline to the first fresh-epoch frame and clears pending. Old-epoch
  frames are never compared or emitted.
- `anchor(Some(current_frame))` replaces baseline/pending and emits `reason = anchor, forced = true` even
  when pixels are static; it is an explicit one-round exception, not a pixel difference.

## Host watcher and delivery

`kernel/src/host/change_watch.rs` owns the host glue. One watcher is keyed by (feed id, feed ROI, scale):
Triggers sharing that key share one local decoded capture stream, while each subscriber keeps its own
policy and detector. With the `browser-host` codec feature (the real `hr-host` build) local sampling
requests `CaptureRequest` JPEG quality 100 — the shipped browser adapter supports `jpeg`/`png` but not
`raw` — and the host decodes that bounded JPEG to tightly packed RGBA8 before the detector (zune-jpeg;
quality 100 keeps quantization small, but JPEG is still lossy: this is decoded display RGB, not the
bit-exact RGBA8 a raw test device returns; sub-threshold subtle changes near noise limits should be
judged on those decoded pixels). Raw-only builds without `browser-host` keep requesting `raw`. The feed
ROI is converted to CSS through the current scene and the feed scale; the Bridge issues the request. A
watcher has at most one capture in flight, bounded by `capture.change.timeout_ms`. Replies for abandoned/
old tickets are ignored as `stale` (bounded 64-entry forgotten-ticket set). Before decode, decoded
`w*h*4` bytes and compressed wire bytes must each be <= `max_frame_bytes` (nonzero w/h, checked
multiplication), so decode allocation and input are bounded. A reply is rejected (no buffered pixels,
no event) for a stale epoch/generation, a format other than raw RGBA8 or JPEG, wrong raw pixel
length/JPEG decoded length or undecodable JPEG, a reported geometry/ROI that does not fit the requested
feed, or either byte budget over `max_frame_bytes`. A Reporting Device geometry is matched against the
requested region; a device that omits the optional report (RecordingDevice) is labelled with the exact
ROI the watcher requested. No reply is synthesized and no failure is turned into a frame.

Decoded RGBA8 frames (from raw replies or bounded JPEG) enter the bounded PreRoll timeline/shared frame
table through `store_watcher_frame`; they are not published to the global latest FrameStore. The `Event::FrameChange { feed, frame_seq, captured_us,
reason, bboxes, settled, forced }` is **directed** to the actual emitter: the watcher's pending item keeps
its `Handle` and subscriber configuration version. The host checks the version before each delivery
attempt, then calls the crate-private `Kernel::deliver_frame_change_to(target, event, ...)`.
Generic `Kernel::deliver(Event::FrameChange)` never broadcasts by numeric feed id (feed ids are local to
each Trigger's `capture.feeds`), and no user-visible event field can name another target. The directed
method re-checks the live generation, FrameChange source, matching own feed id and current
`VIEW`+`CAPTURE` rights; the firing branch also re-checks those rights before admission/charge. It then
goes through the ordinary admission, RPM/ring, permission, round and encoder path; a returned turn must
belong to that target. `deliver_live` encodes the latest authorized watcher frame for the round's own feed
as `PreparedBlock`; a missing/too-old/foreign frame degrades through the existing Missing/Stale path
rather than fabricating input. No fixed-rate timer is created for a FrameChange Trigger, and PreRoll does
not run a second live capture stream for it.

A `frame.change` observation event (diagnostic bus data) carries feed, frame_seq, captured_us, epoch,
reason, settled, forced, bboxes, algorithm and algorithm_version. Exactly one such `Emit` is queued per
subscriber per decision, so multi-hotspot pixel change produces one round summary and never wakes a
different Trigger on the same feed/ROI/scale. Silent model completion on a FrameChange round leaves the
instance Running (no automatic Grace confirmation for the same frame), while explicit renewal/Effects
continue under normal lifecycle rules. An `Event::FrameChange` accepted by the kernel charges its normal
fire/admission; retries for a temporarily capped/admission-refused subscriber keep one coalesced pending
event per Trigger instead of an unbounded queue. Ineligible, paused, revoked, expired, exhausted or stopped
subscribers drop queued events. Shared-watcher subscribers keep independent policy, detector, baseline, ROI,
cooldown and fire accounting; a replay/retry targets only the original emitter.

Within a batch of new directed changes the host offers higher `schedule.priority` first. Ties keep
queue order. New arrivals go behind already queued decisions. Replacing the sample for a waiting
subscriber keeps its position, so a busy producer cannot take every released slot from its peer.
This does not displace a running request. A queued refusal emits `admission.wait`
with the elapsed wait. A concurrency wait is retried on a lane release (the kernel's release
epoch changes). A genuinely full model pool waits for its actual refund or a new usable burst
allowance. When `model_pool_refund` cannot certify a full pool (a reservation projection, or a
boost case it cannot certify), the refusal records an **absolute** base-rate fallback,
`now + (60 s / base_rpm).clamp(1 s, 60 s)`: `2 s` at W1's `base_rpm=30`, with a `1 s` floor so an
extremely high `base_rpm` (60,000 would otherwise give 1 ms) cannot become a millisecond poll.
The fallback is stored when the refusal happens and is never recomputed from later wake queries,
so repeated `next_wake_us`/`step` round trips cannot slide it or retry on every step. At the
instant one real admission attempt is made, still under the unchanged quota and projection; a
repeated refusal records a fresh absolute fallback while the wait keeps its original start and
emits the elapsed `waited_us`. A genuinely full normal pool certifies its real
`model_pool_refund = Some(earliest normal start + 60 s)`; that exact refund is stored in the wait
and wins over every nominal fallback slot. A new usable burst allowance can still retry
immediately. A new sample coalesced into the same revision retains its wait and queue position.
Other watcher timers, due items and higher-priority decisions keep their own earlier wake/deadline
and are not delayed by a parked decision. Before dispatch the host still checks the original
subscriber, revision and live permissions, and the kernel still decides admission.

A directed `FrameChange` is **not** classified as an `event_source` in this kernel revision: it
still goes through the non-event-source scheduled admission path. Every genuine admission refusal
of a FrameChange therefore emits the host watcher's `admission.wait` **and** one paired
`trigger.tick` with `outcome=admission_wait`, reason `global_admission`, and increments
`ticks_admission_refused` (the W1 raw seq396/397 pairing is this existing legal contract, not the
storm defect). No-spin does not mean zero ticks: while the coalesced decision is parked there is no
offer/refusal and therefore no new `admission.wait` or tick; each real reason-transfer/fallback
retry contributes exactly one paired tick, and a successful retry contributes none. Periodic
Triggers keep their own tick ledger unchanged.

Both normal and fallback `frame.change` observations carry `config_version`. A queued decision belongs
to that revision, even when an edit reuses the same feed number. If a delivery attempt sees a newer
effective revision, the host emits `change.event_discarded` with reason `config_changed`, feed,
frame_seq, config_version and current_version. It starts no round and charges no fire. This applies to
all revision changes, including edits outside the detector. A new observation under the current
revision can still fire. Coalescing within the queue continues to keep only the newest decision.

### Reading the triggering sample in a local program

A trusted `Body::Thread` entry can call `ProgramCtx::change_frame()` to inspect the exact RGBA
sample behind the directed decision. Match its `sequence` to `frame_seq` on the observation.
The Host binds a weak reference at observation time. Queuing a decision or a round does not
keep the pixel buffer alive. If the sample is gone, the method returns `None`. An entry can
skip that observation or signal that it needs a fresh one.

Each read requires the active invocation, live RUN, VIEW and CAPTURE rights, the original
configuration revision and scene generation, and an unexpired Trigger. The feed must use
device scale, a latest window and a format list including raw. The sample must match the
physical region exactly, fit both byte limits, and be fresh under the window and Trigger
validity limits. The method returns `None` if any check fails. A caller that already holds an
Arc keeps those bytes after revocation. Sending a signal with the sequence grants no access.

A successful read also binds the original capture time and the earlier of the feed and
Trigger age limits to this invocation. A subsequent effect waiting for a resource becomes
`Stale` at the deadline. A dispatch before it passes only the remaining time to the device.
Later captures and repeat reads cannot refresh that deadline. Unread samples and failed
reads add no limit to the program's actions.

Reading either `change_frame()` or a latest frame taints the whole Program invocation,
not only its frame requests. Once its evidence is no longer live (at the absolute
deadline, or after an observed scene identity change whose generation differs from the
inherited evidence generation, including a change-frame sample from an older scene),
an ordinary `signal` delivers zero and emits a payload-free
`intent.refused` with reason `stale_frame_evidence`; an ordinary `call` returns
`CallFailed` with that reason and the same audit event. No subscriber, builtin intent,
child round or effect is created, and arguments are not copied into the audit record.
Effects keep their existing `Stale` settlement and real receipts. Reply, text and renew
are not widened into side effects by this taint rule.

Before the deadline, every plain call and signal from an evidence-bearing turn carries
the same minima through every Target kind: Program, Function and Kernel builtin children
receive the caller's earliest evidence anchor, absolute action deadline and issued
generation before `dispatch_turn` starts, and Macro or LLM turns retain and relay those
values instead of laundering or overwriting them. Macro's program, signal and model
steps check the inherited deadline and current scene generation before kernel delivery
or starting external inference, as do its new physical effect steps before a device
effect. Output-only Macro effects (`speak`/`display`/`announce`/`capture`) and explicit
`key_up`/`button_up` cleanup are exempt from that new evidence refusal only: existing
ticket, rights, scope, time and kernel/receipt checks still decide them, so a key held
before a scene move can still be explicitly released. This cleanup exemption is not
permission for a new physical action. A pending Macro model step
is checked again before admission actually starts its transport; inference already sent
is not retracted. Its model tool events are ignored and only text returns to the runner,
so later physical steps still face these gates. LLM assembly takes minima of its own
images and any inherited bounds; after merging it refreshes the caller twin used by model
intents. An expired model `macro`/`define`/`publish` intent is refused with
`stale_frame_evidence` by `macro_host::handle_intent`'s own live-evidence gate before
invocation or publication; these intents do not go through `start_call`. A plain
physical raw model effect (Functions/Compact/Symbols) whose recorded or inherited
evidence generation is `Some(g)` with `g != host.scene().generation` is likewise
refused with `stale_frame_evidence` in `effect_intent` before permission checks,
dependency parking or kernel enqueue (and emits no `effect.queued`). When that
generation is `None` or equals the current `scene.generation`, a merely time-expired
raw effect does not trigger this top-level refusal. One that passes the other ordinary
checks (including allowed-action, action-budget, dependency, translation and codec
checks) and is actually admitted at the kernel/Tools enqueue emits `effect.queued`;
when kernel reserve/final dispatch validates it with `now >= deadline`, it settles as
`Stale` and emits `effect.rejected` with reason
`stale before dispatch: the effect missed its freshness window`, preserving the
round's `stale_actions`, timeline and ledger accounting; it never dispatches or acts.
Other earlier refusals (such as a disallowed action or exhausted action budget),
dependency parking, cancellation or existing settlement paths can still decide an
effect first: not every time-expired raw effect is necessarily queued or settled as
Stale. Selector effects (`Any`/`Track`) still take the complete live-evidence gate through
`with_turn`, `tool_effect` and `start_call`, so an expired selector is refused before
its call is created whether time or generation has expired. Output-only delivery and
explicit KeyUp cleanup keep their existing checks rather than acquiring this new refusal.
A grandchild inherits through its own call or signal, taking minima only:
it can neither revive an older ancestor's provenance nor extend it with a later frame.
These new gates only apply to turns that actually carry frame evidence; validity alone on an evidence-free LLM or Macro turn
still follows its prior call/signal/effect path and is not labelled `stale_frame_evidence`.
Evidence-free Programs and periodic RPC/model paths remain unchanged. A replacement of
a change-frame sample within the same scene generation is not itself a generation move;
the absolute captured deadline still bounds all outbound egress.

When the host detects a new scene generation, it expires program input and local
Macro/LLM effect rounds carrying an inherited generation that are still waiting for
dispatch; queued Macro effects expire even though their target is not a Program. An
ordinary LLM model stream is not a local effect round: if it carries inherited generation,
each Waiting physical tool call in its open round expires individually (Output-only and
explicit release calls stay exempt; calls enqueued later inherit the same rule). The
stream's time deadline, open lifecycle and already Running/Success receipts are not
rewritten by that per-call expiry, and the stale call settles as rejected rather than
applied. Physical raw LLM effects emitted only after the move are refused by the host
before enqueue; Output-only and explicit release calls remain subject to their existing
checks instead. A program that read the old change sample also gets `Stale` for new input based
on that invocation, even if the page returns to its previous URL. A DOM revision alone
does not change the generation. In-flight physical actions keep their actual receipts;
already-sent inference is not retracted. Output and explicit key or button releases keep
their existing checks.

Ordinary captures continue to supply `latest_frame()`. Watcher samples remain in the
bounded media timeline and never replace the program publisher. A program that needs
the triggering pixels should use `change_frame()`. Delegated call frames still use
`received_frame()`. Managed workers have no new interface.

### Reading the latest frame in a local program

`latest_frame()`, `frame_roi(roi)` and `pin_frame(roi)` share one host read gate. Each read
requires the active invocation, live VIEW and the declared capture region, and returns
`None` unless the published frame's scene epoch and publication generation match the
current scene. A frame published with a scene generation must match the current generation.
The low-level `FrameStore::publish` without a generation is the trusted host/test seam;
production captures use `publish_in_scene(frame, current generation)`. A real scene identity
change clears `FrameStore` (the initial observation is not a change), so even that trusted
seam cannot carry pixels into the next scene.

With `browser-host`, an in-process program can request a region of a published JPEG or
PNG. A restricted `latest_frame()` that needs a crop follows the same path. The host
checks the region before queuing work. Its existing short worker decodes the image and
returns only the requested RGBA8 region to the host. The host checks the original
publication by allocation identity, the scene generation, current rights and age
again before sending the region to the program. A new publication with the same frame
ID cannot complete an old read. Repeated reads can use the bounded per-publication cache.
The program's wall-clock timeout and the host's reply settle the same request once.
A late result cannot add evidence after the caller has given up, even if the host clock
has not advanced.

The source must have one image pixel per physical pixel, at most 8192 pixels per side
and at most 64 MiB of decoded RGBA8 data. A full worker queue, decode failure, cancellation
or invalidated read returns no image and binds no new evidence. Whole-frame reads within
the grant keep their existing representation. Only raw publications support `pin_frame`,
even after a successful crop of an encoded frame.

The host clock must not be earlier than the frame's `captured_us`. Freshness is half-open:
a read succeeds only while `now - captured_us < effective limit`; at the exact limit it
returns `None`, the same boundary at which the kernel rejects a queued action. The effective
limit is the earliest `window.latest.max_age_ms` among the round's declared capture feeds
and its `validity.max_age_ms`, if any. When the round declares no latest window, the
contract's default `LatestWindow` age of 1000 ms applies; an undeclared age is never
unbounded. `change_frame()` uses the same half-open age boundary.

A successful read binds the frame's capture time, the earlier of the feed and Trigger age
limits, and its issuance generation to the invocation, exactly like a successful
`change_frame()` read. Later `submit`/`act` calls inherit that hard deadline and only pass
the remaining TTL to the device. Repeat successful reads take the earlier capture time,
deadline and generation and never refresh actions already queued. The generation is a
minimum, never an upward overwrite: a round that held G1 evidence remains tagged G1 after a
URL-only or epoch move even when a later `latest_frame`/`frame_roi`/`pin_frame` returns fresh
G2 pixels. Those fresh reads do not re-arm actions (they stay `Stale`) and cannot re-sign an
old pin or delegated resource. A `pin_frame` format failure is validated by the host before
evidence is committed, so a failed pin returns `None` and adds no deadline or generation.

`pin_frame` pins a raw RGBA snapshot and records the scene generation in which the pin was
issued. `call_with_frame` refuses a pin once its evidence deadline passed, its epoch moved,
its issued generation differs from the current scene, or the round's earliest evidence
tag is stale; `received_frame()` and `received_tiles()` return `None` after the deadline or
any observed generation move, and `forward_frame` refuses to relay then. A delegated
resource carries its issued generation and absolute action deadline. Frame-carrying calls
inherit the caller's evidence anchor, earliest generation and absolute action deadline: the
earlier of the evidence deadline and validity anchored at
`min(opportunity_us, evidence_us)`. `Kernel::call_inner` refuses at `now >= deadline` and
passes the effective deadline to the child, so a child cannot outlive the parent's validity
window or an old capture's TTL. A child's fresh read in the current generation does not
revive its inherited old resource.

Managed ROI paths use the same kernel invariant. Auto-attached managed input reads only the
current-generation latest frame, requires `age < min(feed.window.latest.max_age_ms,
validity)`, and adopts the earliest capture time, evidence deadline and generation into the
live Turn while issuing the resource with that adopted generation and absolute deadline.
A successful attach also merges the same triple into the host-owned `RoundState` field by
field with `min`: an earlier anchor/deadline or older generation already recorded on the
round is never replaced, generation zero remains a real value, and a failed attach adds
nothing. The merge makes `action_deadline_us()`, `next_wake_us()` and on-time `Stale`
settlement of queued local effects see the same hard deadline as the Turn. A managed runner
that moved its round out of the host table keeps that `RoundState` and applies the same
update; the Turn remains the final action gate. `grant_managed_roi` checks
`frame_argument_live` before mapping or duplicating any ROI, and the FWD1 relay checks that
gate before consuming the parent delegation or calling `Kernel::call`. An expired or
old-generation managed frame is refused without granting pixels to worker or sink.
Delegation cannot extend the lifetime of an old capture. Captures requested in an older
scene generation are dropped when their reply arrives and neither enter the timeline nor
replace the program publisher.

- A watcher subscriber exists only while its Trigger is live, not stopped, status is Running/PendingGrace/
  InGrace, has both `VIEW` and `CAPTURE`, its config is a valid frame_change source and its own feed exists.
  Sync runs on `Host::register`, before sampling and again at the drive tail; removing a subscriber
  discards its detector/baseline/pending; an empty watcher cancels its in-flight ticket and drops its frame
  buffer. Lost VIEW/CAPTURE, pause, stop, expiry, exhaustion, config replacement and
  `capture.change.enabled=false` therefore cause no further capture or dispatch. A Trigger not satisfying
  these conditions never creates a watcher. Starting the last allowed turn (including
  `renew_mode=once`) releases the subscription even if that turn is still running.
  A paused confirmation or one draining toward a replacement also stops sampling.
  A temporary in-flight or admission limit still allows sampling and coalescing.
- A static host configuration that omits `rights` gives a frame_change Trigger VIEW and CAPTURE
  by default. An explicit list is authoritative. Dynamic `tg new`, `copy` and `reincarnate`
  require both live kernel bits on the creator when the resulting source is frame_change.
  Refusal leaves the instance table, grants and prior generation intact. A `new self` child
  starts no watcher while waiting for its parent to commit. The kernel checks both bits again
  at activation and retires the reservation if either was withdrawn. Once active, the child
  has its own independently revocable permissions. A checkpoint taken before commit
  records the reserved generation as revoked. Recovery never starts a watcher for it,
  even on explicit resume. See [recovery](RECOVERY.md) for older snapshots.
- The host reconciles newly created Triggers at the drive tail. `next_wake_us` also
  offers a bounded immediate wake for an uncovered eligible live FrameChange subscriber only when the
  cap-aware `would_admit` holds: an existing same-key watcher will survive pruning (append/update uses no
  new watcher slot), or after stale-subscriber pruning fewer than `capture.change.max_watchers` watcher
  keys remain so a new slot can be created. Permanently capped distinct-key subscribers never force
  `now+1ms`; existing watcher sample/timeout timers remain the only wakes. A slot freed by stop/revoke/
  pause/expiry is therefore picked up by the waiting capped key on the normal bounded pass without a
  spin. `watchers_capped` counts distinct active capped episodes keyed by (Trigger Handle, config version,
  watcher key): repeated register/early/tail sync passes do not inflate it; admission or leaving the
  active desired set ends the episode. A real-clock `Host::run` regression covers dynamic `tg new base`
  frame_change creation and automatic settled firing.
- `Host::estop` clears every watcher, pending capture and queued FrameChange event. Scene epoch/revision
  changes (`on_scene_changed`) cancel pending captures, clear all private baselines/candidates and queued
  events, and arm a fresh-epoch anchor. No old-epoch frame can be delivered to the new epoch.
- Device replies can arrive before the next scheduler pass. At receipt the Host checks the
  capture deadline, scene and each subscriber's live handle, expiry, permissions and revision.
  The same checks govern failed captures that might use a baseline. Revoked subscribers emit
  no new `frame.change` observation. A live peer can still use a shared reply. With no live
  subscriber the watcher skips decoding and storage. At or past the deadline the reply is
  stale. A later timely capture can still satisfy a pending anchor.
- Anchors: trusted `user_input` `click | pointerdown | dblclick | doubleclick | keydown | text | input |
  type` events arm one anchor capture/round; hover, move, scroll and wheel do not. A later scene change
  (after the first observation) arms a fresh-epoch anchor. An anchor whose capture fails can still
  use the latest current-epoch baseline. With no usable frame it emits nothing.
- Set `capture.change.voice_query_anchor` to `true` to have the Host call
  `note_change_anchor(now)` when a trusted local [voice Query](VOICE.md) starts its admitted round.
  The default is `false`. A queued Query waits for dispatch. Rejected, duplicate and redirected
  pending Queries do not request captures. Each live subscriber needs its own VIEW and CAPTURE
  and pays its usual dispatch cost. Watchers receive only the ordinary anchor signal. They can
  observe its timing but receive no transcript, utterance ID or voice authority.
  Multiple requests before a sample can coalesce. A current-epoch capture already in flight
  can supply the frame, so the image need not postdate the Query.

## Evidence and limits

`kernel/tests/change_watch.rs` drives the formal Host + RecordingDevice + ScriptedTransport: the original
9 single-Trigger cases plus r2 regressions for shared-watcher policy/ROI isolation (different ROI keys and
distinct ROI frames), a Standard subscriber not woken/charged by an Off emitter, revoked-VIEW isolation,
two emitters each exactly one round/fire, direct register wake without a step, real-clock `Host::run` with
dynamic `tg new base` frame_change sampling and settled firing, model-`tg` pause/resume/stop watcher
drop/resume, CAPTURE revocation/expiry/stop/estop, lifecycle-disabled, malformed format/size/ROI replies,
late-ticket timeout/Stale, anchor with no usable frame never fabricated, Program target frame_change,
cooldown merge, scene epoch reset and slow-in-flight capped deferred-event retry. r3 adds cap formal
regressions: `max_watchers=1` with two distinct keys keeps the uncapped watcher sampling at its normal
50ms deadline (`next_wake` >=10ms, no 1ms spin) and `watchers_capped` at exactly one across repeated
sync/tail passes; default cap 16 with 17 distinct keys admits 16 and caps exactly one; releasing a slot
by stop or VIEW revoke lets the capped key take over, drops the old watcher and does not re-inflate or
spin; multiple same-key subscribers consume no additional slot even at cap 1 and each gets one directed
round. `kernel/src/change.rs`
unit tests cover the pure state machine (static, noise/area, cursor mask, settle, max-wait, A->B->A,
scroll, cooldown, multi-hotspot, epoch, anchor, three noise tiers).

The shared-frame admission tests cover one occupied model slot, high-priority dispatch after
release, sustained shared contention, coalescing under a full RPM budget, the exact refund instant,
a new burst and VIEW revocation. Four manual-clock regressions cover the W1 admission-wait shape:
`projection_refused_frame_change_after_lane_release_parks_until_absolute_fallback` drives a
concurrency wait through a real release epoch into an RPM projection refusal with fewer recorded
starts than the base allowance, walks 1 µs, 1 ms and 1.5 s steps plus a due high-priority Program
timer, and uses event/tick-ledger baselines to assert zero new `admission.wait` or paired
`trigger.tick admission_wait` while parked before the exact 2 s fallback (the one legal tick per
genuine concurrency/Rpm refusal is preserved, not suppressed). It then expires the starts and
verifies that the bounded retry admits once; it does not claim a full-pool refund because
`model_pool_refund` is None at 2/30 recorded starts;
`full_w1_normal_pool_refund_wakes_frame_change_exactly_without_fallback_retries` fills the real W1
30-12=18 normal pool, releases its lanes while retaining the recorded starts, proves the certified
refund wins over nominal 2 s/4 s fallback probes and admits exactly at `now0+60 s`;
`projection_refused_frame_change_without_pool_starts_parks_to_absolute_fallback` proves the
no-recorded-start path parks on the stored absolute fallback (not a sliding `now + slot`), retries
exactly once per 2 s slot and keeps `waited_us` continuous;
`high_rpm_projection_fallback_has_a_one_second_floor` uses `base_rpm=60,000` (normal allowance
55,000 after voice_rpm 5,000) and a 1 ms periodic reserve to prove the fallback is 1 s, not the
former 1 ms clamp: no attempt at `t1+1 ms`, one retry at `t1+1 s`, one per absolute 1 s slot.
All four assertions drive only `ManualClock`/explicit `Host::step(now)`; the shared
`World::build_with_config` setup still uses its pre-existing 2 ms helper loop to establish the
scene, but no admission deadline or assertion depends on wall sleep, Chrome, a provider or
credentials. The first regression also holds its model streams with `ScriptedTransport`
`Step::Block`: otherwise a background scripted worker can finish the reserve's text-only
periodic round inside the final `Host.step`, entering `PendingGrace`; the same-step Grace
confirmation consumes one admission lane even though it does not count as a fire. That CI
scheduling race made the aggregate `(charged, refused)` read `(5, 3)` instead of `(4, 3)` while
T2's fires, waits, ticks and parked no-spin assertions were unchanged. Holding the streams
removes the unrelated timing charge rather than relaxing those assertions.
The reserved voice lane is for external voice owners.

Run `npm run test:browser -- wave2_p07_real_chrome` with local Chrome for two real adapter
cases. Both use a loopback model. One changes the page and handles a click. The second paints
only canvas pixels and checks the two settled changes without a scene revision.
The `watcher_reply` tests use a held device response and a manual clock to exercise revocation,
edits, expiry, timeout and a shared peer on the exact polling boundary.

The `derived_watcher` tests also exercise a model issuing `tg delete`. Creation alone does
not grant deletion. A target-specific delete grant permits retirement and sampling stops.
A later generation in the same slot requires a new grant.

An anchor with no usable frame emits no synthetic event. The Host logs
`change.frame_rejected` on capture failure and produces no separate FrameMissing bus event.
