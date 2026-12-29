//! Offline cold Program inputs on a fresh Host per sample. Run from kernel:
//!
//! cargo run --offline --locked --no-default-features --example bench_program_input -- 3
//! cargo test --offline --locked --all-features --example bench_program_input
//!
//! Each JSONL sample starts just before Host::deliver. Times are relative
//! microseconds on one Instant (perf::Probe), including synchronous observer
//! cost. The Host is already configured and has seen its synthetic scene.
//! The worker calls ctx.act, the Host queues it, TimedDevice stamps entry to
//! send. act_poll is the time TimedDevice sees the one act reply returned
//! by Device::poll. The pump can observe it before Host emits dispatched.
//! receipt is the observer callback for Host's later effect settlement.
//! release_reply records the input.released callback, separately from the
//! release send. RecordingDevice reports no physical keys lifted.
//!
//! The neighbor is a second Program Trigger. In revoke it must finish while
//! the first act is still pending. Other arms deliver it immediately after
//! the primary. Rejection fails the worker. Revoke withdraws the unstarted
//! hold, requiring a rejected receipt, confirmed cancellation and a scoped
//! best-effort release. A matched negative case still counts as rejected.
//!
//! After both deliveries and any revocation, runner_idle marks the first
//! post-step sample with no busy program runners. first_idle also requires
//! empty rounds and zero per DeviceBridge::outstanding. drained additionally
//! requires a matching release reply where expected. These checks do not
//! wait for archive writes. Missing stages stay null, including a missing
//! or ambiguous act poll. Check problems before using a time.
//! The process exits nonzero on any mismatch, after reporting every sample.
//! Compare like arms and builds separately. With sqlite (including
//! --all-features), Host opens its default temporary SQLite archive before
//! the sample starts. host_dropped includes teardown. There is no real
//! device, model or network in this bounded diagnostic.

use hyperreactor_kernel::{
    Handle, Rights, Ring,
    adapter::{ActOp, DeviceRequest, ReleaseRequest},
    entries::Access,
    host::{
        Host, HostDeps,
        config::HostConfig,
        program::{Body, EntrySpec, ProgramCtx, ProgramSpec},
        testing::{
            ActScript, RecordingDevice,
            perf::{self, Probe, ProbeClock, TimedDevice},
            scene,
        },
    },
    obs::{EventKind, ObsEvent, bus::EventObserver},
    programs::{Limits, Policy},
    tools::{Action, Status},
    triggers::Event,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

const LIMIT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Arm {
    Applied,
    Rejected,
    Revoke,
}

const ARMS: [Arm; 3] = [Arm::Applied, Arm::Rejected, Arm::Revoke];

fn setup(clock: &Arc<Probe>, device: Arc<TimedDevice>, call: Arc<Mutex<Option<u64>>>) -> Host {
    let mut deps = HostDeps::new(device);
    deps.clock = Arc::new(ProbeClock(clock.clone()));
    deps.programs = perf::noop_registry(clock.clone(), None);
    let clock = clock.clone();
    let limits = Limits {
        concurrency: 1.try_into().unwrap(),
        pending_per_trigger: 1.try_into().unwrap(),
        default: Policy::Ordered,
        rights: Rights::ALL,
    };
    let worker = ProgramSpec::new(perf::EFFECT_PROGRAM, limits).entry(EntrySpec {
        name: "hold".into(),
        access: Access::Exclusive,
        default: Policy::Ordered,
        rights: Rights::ALL,
        body: Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
            *call.lock().unwrap() = Some(clock.now_us());
            match ctx.act(Action::HoldKey { code: 0x10 }) {
                Ok(Status::Success) => Ok(()),
                _ => Err("hold failed".into()),
            }
        })),
    });
    assert!(deps.programs.install(worker));
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    config.concurrency.slots = 2;
    config.security.policy = perf::open_policy();
    Host::new(config, deps)
}

type Stamps = Vec<(u64, ObsEvent)>;

fn sample(arm: Arm, iteration: usize) -> Value {
    let clock = Probe::new(true);
    let fake = Arc::new(RecordingDevice::new(scene(
        "https://example.invalid/",
        1,
        1,
    )));
    match arm {
        Arm::Applied => {}
        Arm::Rejected => fake.script([ActScript::rejected("not held")]),
        Arm::Revoke => fake.hold_acts(true),
    }
    let device = Arc::new(TimedDevice::wrap(clock.clone(), fake.clone()));
    let call = Arc::new(Mutex::new(None));
    let mut host = setup(&clock, device.clone(), call.clone());
    let ready = perf::drive_until(&mut host, &clock, LIMIT, |h| h.scene().observed);
    let mut register = |slot, program, name| {
        host.register(
            slot,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(perf::external_program(program, name, name, Some(1))),
            clock.now_us(),
        )
        .expect("valid program fixture")
    };
    let owner = register(0, perf::EFFECT_PROGRAM, "hold");
    let neighbor = register(1, perf::NOOP_PROGRAM, "noop");

    let events = Arc::new(Mutex::new(Stamps::new()));
    let observed = events.clone();
    let observer_clock = clock.clone();
    host.bus().add_observer(EventObserver::new(move |event| {
        let now = observer_clock.now_us();
        observed.lock().unwrap().push((now, event.clone()));
    }));

    let external = |name: &str| Event::ExternalChannel {
        channel: name.into(),
    };
    let input = external("hold");
    let noop = external("noop");
    let start = clock.now_us();
    let admitted = host.deliver(input, start);
    let revoke = arm == Arm::Revoke;
    let mut pending = !revoke || perf::drive_until(&mut host, &clock, LIMIT, |_| fake.held() == 1);
    let neighbor_at = clock.now_us();
    let other = host.deliver(noop, neighbor_at);
    let mut revoke_at = None;
    let mut revoked = false;
    if revoke {
        perf::drive_until(&mut host, &clock, LIMIT, |_| {
            events
                .lock()
                .unwrap()
                .iter()
                .any(|(_, e)| e.trigger == Some(neighbor) && e.kind == EventKind::RoundFinished)
        });
        // The neighbor must finish while the original action is still held.
        pending &= fake.held() == 1;
        revoke_at = Some(clock.now_us());
        revoked = host
            .kernel_mut()
            .revoke(None, owner, Rights::RUN, |_, _, _| true);
    }
    let release_required = arm != Arm::Rejected;
    // An empty outstanding count alone cannot prove a release was acknowledged.
    let mut runner_idle = None;
    let mut first_idle = None;
    let mut release_pending_at_idle = false;
    let drained = perf::drive_until(&mut host, &clock, LIMIT, |h| {
        if h.programs_busy() {
            return false;
        }
        runner_idle.get_or_insert_with(|| clock.now_us() - start);
        if !h.rounds().is_empty() || h.bridge().outstanding() != 0 {
            return false;
        }
        let complete = !release_required
            || events
                .lock()
                .unwrap()
                .iter()
                .any(|(_, e)| e.kind.as_str() == "input.released");
        if first_idle.is_none() {
            first_idle = Some(clock.now_us() - start);
            release_pending_at_idle = !complete;
        }
        complete
    });
    let drain_at = clock.now_us();
    host.shutdown();
    drop(host);
    let exit_at = clock.now_us();
    let events = events.lock().unwrap();
    let sends = device.sends();
    let sends = sends.lock().unwrap();
    let act = sends.iter().filter(|s| s.kind == "act").collect::<Vec<_>>();
    let release = sends
        .iter()
        .filter(|s| s.kind == "release")
        .collect::<Vec<_>>();

    let only = |source: Option<Handle>, kinds: &[EventKind]| {
        let mut matches = events.iter().filter(|(_, e)| {
            source.is_none_or(|s| Some(s) == e.trigger) && kinds.contains(&e.kind)
        });
        matches.next().filter(|_| matches.next().is_none())
    };
    use EventKind::*;
    let fired = only(Some(owner), &[TriggerFired]);
    let round = only(Some(owner), &[RoundStarted]);
    let queued = only(None, &[EffectQueued]);
    let dispatch = only(None, &[EffectDispatched]);
    let receipt = only(None, &[EffectApplied, EffectRejected, EffectUncertain]);
    let terminal = only(Some(owner), &[RoundFinished, RoundAborted]);
    let finished = only(Some(owner), &[ProgramFinished]);
    let neighbor_done = only(Some(neighbor), &[RoundFinished, RoundAborted]);
    let releases: Vec<_> = events
        .iter()
        .filter(|(_, e)| e.kind.as_str() == "input.released")
        .collect();
    let released = releases.first().copied();
    let round_id = round.and_then(|(_, e)| e.round);
    let effect_id = queued.and_then(|(_, e)| e.data["effect_id"].as_u64());
    let act_ticket = act.first().map(|s| s.ticket);
    let time = |stamp: Option<&(u64, ObsEvent)>| stamp.map(|(t, _)| t - start);
    let call_at = call.lock().unwrap().map(|t| t - start);
    let send_at = act.first().map(|s| s.at_us - start);
    let act_poll = match (act.as_slice(), device.act_acks().as_slice()) {
        ([_], [at]) => at.checked_sub(start),
        _ => None,
    };
    let mut problems = Vec::new();
    if !ready || admitted != 1 || other != 1 {
        problems.push("admission");
    }
    if !drained || fake.held() != 0 {
        problems.push("drain");
    }
    if !neighbor_done.is_some_and(|(t, e)| {
        e.kind == RoundFinished && *t >= neighbor_at && *t <= revoke_at.unwrap_or(drain_at)
    }) {
        problems.push("neighbor");
    }
    if revoke
        && (!pending
            || !revoked
            || !matches!((revoke_at, act_poll), (Some(r), Some(p)) if r - start <= p)
            || !fake
                .cancels()
                .iter()
                .flatten()
                .any(|t| Some(t.get()) == act_ticket))
    {
        problems.push("withdrawal");
    }
    if !matches!(act.as_slice(), [s] if s.op == Some(ActOp::HoldKey))
        || round_id.is_none()
        || effect_id.is_none()
        || ![queued, dispatch, receipt].into_iter().all(|event| {
            event.is_some_and(|(_, e)| {
                e.trigger == Some(owner)
                    && e.round == round_id
                    && e.data["effect_id"].as_u64() == effect_id
                    && (e.kind == EffectQueued || e.data["ticket"].as_u64() == act_ticket)
            })
        })
    {
        problems.push("effect_identity");
    }
    let (effect_kind, round_kind, status) = match arm {
        Arm::Applied => (EffectApplied, RoundFinished, "finished"),
        Arm::Rejected => (EffectRejected, RoundAborted, "failed"),
        Arm::Revoke => (EffectRejected, RoundAborted, "cancelled"),
    };
    if !receipt.is_some_and(|(_, e)| e.kind == effect_kind) {
        problems.push("effect_terminal");
    }
    let ordered = [
        time(fired),
        time(round),
        call_at,
        time(queued),
        send_at,
        time(dispatch),
        time(receipt),
    ];
    if ordered.contains(&None) || !ordered.is_sorted() {
        problems.push("action_stages");
    }
    if !matches!((send_at, act_poll, time(receipt)), (Some(s), Some(p), Some(r)) if s <= p && p <= r)
    {
        problems.push("act_poll");
    }
    if !terminal.is_some_and(|(_, e)| e.round == round_id && e.kind == round_kind)
        || !finished.is_some_and(|(_, e)| {
            e.round == round_id
                && e.data["status"] == status
                && (!revoke || (e.data["confirmed"] == true && e.data["detached"] == false))
        })
    {
        problems.push("round_terminal");
    }
    let scoped = fake.requests().iter().all(|(_, req, _)| match req {
        DeviceRequest::Release(scope) => *scope == ReleaseRequest::keys(&["Shift"]),
        _ => true,
    });
    let paired = scoped && release_matches(release_required, round_id, &release, &releases);
    if !paired {
        problems.push("release_pair");
    }
    json!({
        "type": "sample", "arm": arm, "iteration": iteration, "problems": problems,
        "round": round_id, "effect_id": effect_id, "ticket": act_ticket,
        "effect": receipt.map(|(_,e)| e.kind.as_str()),
        "program": finished.map(|(_,e)| &e.data["status"]),
        "release_pending_at_idle": release_pending_at_idle,
        "release_ticket": release.first().map(|s| s.ticket),
        "release_reply_ticket": released.map(|(_,e)| &e.data["ticket"]),
        "us": {
            "trigger_fired": time(fired), "round_started": time(round), "ctx_act": call_at, "queued": time(queued),
            "send": send_at, "dispatched": time(dispatch), "act_poll": act_poll, "receipt": time(receipt),
            "round_terminal": time(terminal), "neighbor_arrival": neighbor_at-start,
            "neighbor_terminal": time(neighbor_done), "revoke": revoke_at.map(|t| t-start),
            "release_send": release.first().map(|s| s.at_us-start), "release_reply": time(released),
            "runner_idle": runner_idle, "first_idle": first_idle,
            "drained": (paired && drained).then_some(drain_at-start), "host_dropped": exit_at-start,
        }
    })
}

fn release_matches(
    required: bool,
    round: Option<u64>,
    sends: &[&perf::SendLog],
    receipts: &[&(u64, ObsEvent)],
) -> bool {
    if !required {
        return sends.is_empty() && receipts.is_empty();
    }
    matches!((sends, receipts), ([s], [(at,e)])
        if s.ticket == e.data["ticket"] && s.at_us <= *at && round.is_some() && e.round == round
        && e.data["requested"]["keys"] == json!(["Shift"]) && e.data["requested"]["buttons"] == json!([])
        && e.data["requested"]["all"] == false)
}

fn main() -> std::process::ExitCode {
    let mut args = std::env::args().skip(1);
    let Some(n) = args
        .next()
        .unwrap_or_else(|| "1".into())
        .parse::<usize>()
        .ok()
        .filter(|n| *n > 0 && args.next().is_none())
    else {
        eprintln!("expected a positive sample count per arm");
        return std::process::ExitCode::FAILURE;
    };
    let target_env = if cfg!(target_env = "msvc") {
        "msvc"
    } else if cfg!(target_env = "gnu") {
        if cfg!(target_abi = "llvm") {
            "gnullvm"
        } else {
            "gnu"
        }
    } else if cfg!(target_env = "musl") {
        "musl"
    } else {
        "other"
    };
    let defaults = HostConfig::default().device;
    println!(
        "{}",
        json!({
            "idle_poll_us": defaults.idle_poll_us, "wake_poll_us": defaults.wake_poll_us,
            "target_env": target_env, "type": "meta", "schema": "program-input-v1", "samples_per_arm": n,
            "os": std::env::consts::OS, "arch": std::env::consts::ARCH, "pointer_bits": usize::BITS,
            "debug_assertions": cfg!(debug_assertions), "sqlite": cfg!(feature="sqlite"),
            "browser_host": cfg!(feature="browser-host"), "ureq": cfg!(feature="ureq"),
        })
    );
    let mut failed = false;
    for arm in ARMS {
        let mut matched = 0;
        let mut outcomes = std::collections::BTreeMap::new();
        let mut pending = 0;
        for i in 0..n {
            let row = sample(arm, i);
            matched += usize::from(row["problems"] == json!([]));
            let effect = row["effect"].as_str().unwrap_or("missing");
            let program = row["program"].as_str().unwrap_or("missing");
            *outcomes
                .entry(format!("{effect}/{program}"))
                .or_insert(0usize) += 1;
            pending += usize::from(row["release_pending_at_idle"] == true);
            println!("{row}");
        }
        let summary = json!({
            "type": "summary", "arm": arm, "matched": matched, "unmatched": n-matched,
            "outcomes": outcomes, "release_pending_at_idle": pending
        });
        println!("{summary}");
        failed |= matched != n;
    }
    std::process::ExitCode::from(u8::from(failed))
}

#[test]
fn staged_program_input_reconciles_wire_and_host() {
    for arm in ARMS {
        let row = sample(arm, 0);
        assert_eq!(row["problems"], json!([]), "{row}");
        let us = &row["us"];
        assert!(us["act_poll"].is_u64());
        assert!(us["runner_idle"].as_u64().unwrap() <= us["first_idle"].as_u64().unwrap());
    }
}

#[test]
fn missing_duplicate_foreign_or_early_release_cannot_count_as_cleanup() {
    let send = perf::SendLog {
        at_us: 100,
        now_us: 90,
        kind: "release",
        op: None,
        point: None,
        ticket: 3,
    };
    let mut event = ObsEvent::new(90, EventKind::Other("input.released".into()));
    event.round = Some(7);
    event.data =
        json!({"ticket": 3, "requested": {"keys": ["Shift"], "buttons": [], "all": false}});
    let receipt = (101, event);
    let check = |receipts: &[&(u64, ObsEvent)]| release_matches(true, Some(7), &[&send], receipts);
    assert!(check(&[&receipt]));
    assert!(!check(&[]));
    assert!(!check(&[&receipt, &receipt]));
    assert!(!check(&[&(99, receipt.1.clone())]));
    assert!(!release_matches(true, Some(8), &[&send], &[&receipt]));
    let mut wrong = receipt.clone();
    wrong.1.data["ticket"] = json!(4);
    assert!(!check(&[&wrong]));
    assert!(!release_matches(false, Some(7), &[&send], &[&receipt]));
}
