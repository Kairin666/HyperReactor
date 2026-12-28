//! W5-3 black-box control-plane tests over the real loopback socket.
//!
//! The Host uses the in-process RecordingDevice and synthetic candidates/model
//! caller; no Provider, browser, Chrome, or external network is contacted.
//! Only the fresh Candidate snapshots and explicitly registered External caller
//! stand in for real device and model input.

use hyperreactor_kernel::{
    Handle, Rights, Ring,
    adapter::Candidate,
    contract::config::{ExternalSpec, RpmClass, SourceKind, TargetKind},
    contract::TriggerConfig,
    host::{
        Host, HostDeps, ManualClock, config::HostConfig,
        program::tools::task_hash,
        testing::{ActScript, RecordingDevice, scene},
    },
    obs::EventKind,
    operator::{
        MAX_OPERATOR_BODY_BYTES, OPERATOR_PATH, OperatorRuntime, OperatorStartError,
        read_operator_token_file,
    },
    targets::{QuarantineReason, Scene, TaskKey},
    triggers::Event,
};
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    process::Command,
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

const NOW: u64 = 2_000_000;
const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const WRONG_TOKEN: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

struct OperatorWorld {
    host: Host,
    device: Arc<RecordingDevice>,
    clock: Arc<ManualClock>,
    caller: Handle,
}

fn candidates() -> Vec<Candidate> {
    vec![
        Candidate {
            object_id: 1, kind: "button".to_owned(), label: "Go".to_owned(),
            x: 100, y: 100, w: 40, h: 20, selected: false, generation: 1,
        },
        Candidate {
            object_id: 2, kind: "button".to_owned(), label: "Stop".to_owned(),
            x: 300, y: 200, w: 40, h: 20, selected: false, generation: 1,
        },
    ]
}

impl OperatorWorld {
    fn new() -> Self {
        let device = Arc::new(RecordingDevice::new(scene("https://example.com/operator", 1, 1)));
        let mut config = HostConfig::default();
        config.concurrency.slots = 8;
        for rule in [
            hyperreactor_kernel::security::Rule::TargetIdentity,
            hyperreactor_kernel::security::Rule::HitTestMissing,
            hyperreactor_kernel::security::Rule::HitTestFailed,
            hyperreactor_kernel::security::Rule::UnidentifiedTarget,
        ] {
            config.security.policy.set(rule, hyperreactor_kernel::security::Mode::Off);
        }
        let mut deps = HostDeps::new(device.clone());
        let clock = Arc::new(ManualClock::new(NOW));
        deps.clock = clock.clone();
        let mut host = Host::try_new(config, deps).expect("synthetic headless host starts");
        let mut caller = TriggerConfig::default();
        caller.source.kind = SourceKind::External;
        caller.source.external = Some(ExternalSpec { channel: "caller".to_owned() });
        caller.target.kind = TargetKind::Llm;
        caller.limits.budget.rpm_class = RpmClass::Shared;
        caller.limits.expires_at_us = Some(u64::MAX / 2);
        let caller = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(caller), NOW).expect("synthetic caller registers");
        for _ in 0..500 {
            if host.scene().observed { break; }
            host.step(NOW);
            thread::sleep(Duration::from_millis(1));
        }
        assert!(host.scene().observed, "recording device observed initial scene");
        let items = candidates();
        host.tools_mut().set_candidates(&items, Scene { namespace: 0, epoch: 1 }, clock.now(), 1.0);
        Self { host, device, clock, caller }
    }

    fn turn(&mut self) -> hyperreactor_kernel::Turn {
        self.host.kernel_mut().trigger(
            self.caller,
            Event::ExternalChannel { channel: "caller".to_owned() },
            self.clock.now(),
            || true,
        ).expect("caller turn starts")
    }

    fn step(&mut self) {
        let now = self.clock.advance(1_000);
        self.host.step(now);
    }

    fn task(&self, name: &str) -> TaskKey {
        TaskKey { scope: 0, id: task_hash(name) }
    }

    /// One explicit synthetic caller invocation of the real `any` tool.
    fn send_any(&mut self, task: &str) -> TaskKey {
        let turn = self.turn();
        let now = self.clock.now();
        let call = self.host.signal_tool(
            "any",
            &turn,
            json!({"task": task, "count": 1, "selector": {"ids": [1]}}),
            now + 1,
        );
        assert!(call.is_some(), "the any tool accepts the synthetic caller");
        assert!(pump_until(self, |world| world.host.rounds().is_empty()), "tool round settles");
        self.host.kernel_mut().fail(turn);
        self.task(task)
    }
}

fn pump_until(world: &mut OperatorWorld, mut done: impl FnMut(&OperatorWorld) -> bool) -> bool {
    for _ in 0..800 {
        if done(world) { return true; }
        world.step();
        thread::sleep(Duration::from_millis(1));
    }
    done(world)
}

fn events(host: &Host, name: &str) -> Vec<Value> {
    host.bus().snapshot(0).into_iter()
        .filter(|event| event.kind == EventKind::Other(name.to_owned()))
        .map(|event| event.data)
        .collect()
}

struct Reply {
    status: u16,
    body: Value,
    raw: String,
}

fn parse_reply(raw: &[u8]) -> Reply {
    let split = raw.windows(4).position(|window| window == b"\r\n\r\n")
        .expect("HTTP header terminator");
    let head = std::str::from_utf8(&raw[..split]).expect("ASCII HTTP headers");
    let status = head.lines().next().expect("status line")
        .split_whitespace().nth(1).expect("status code").parse::<u16>().expect("numeric status");
    let body: Value = serde_json::from_slice(&raw[split + 4..]).expect("JSON response body");
    Reply { status, body, raw: String::from_utf8_lossy(raw).into_owned() }
}

/// Runs one real TCP request against the runtime. The Host/runtime remain on
/// the test thread; a tiny client thread sends bytes and waits for the reply.
fn send_raw(
    host: &mut Host,
    runtime: &mut OperatorRuntime,
    clock: &ManualClock,
    raw: Vec<u8>,
) -> Reply {
    let addr = runtime.local_addr();
    let (sender, receiver) = mpsc::channel::<Vec<u8>>();
    let client = thread::spawn(move || {
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("connect to loopback operator endpoint");
        stream.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
        stream.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
        stream.write_all(&raw).expect("write complete request");
        stream.flush().unwrap();
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).expect("read complete response");
        sender.send(bytes).expect("relay response to control thread");
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    let raw = loop {
        runtime.poll(host, clock.now());
        match receiver.try_recv() {
            Ok(raw) => break raw,
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => panic!("operator client disconnected without a response"),
        }
        assert!(Instant::now() < deadline, "operator request was not answered by the Host control thread");
        thread::sleep(Duration::from_millis(2));
    };
    client.join().expect("operator client thread");
    parse_reply(&raw)
}

fn request_bytes(
    method: &str,
    path: &str,
    host: &str,
    token: Option<&str>,
    operator_header: Option<&str>,
    origin: Option<&str>,
    body: Vec<u8>,
) -> Vec<u8> {
    let mut text = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    if let Some(token) = token { text.push_str(&format!("Authorization: Bearer {token}\r\n")); }
    if let Some(marker) = operator_header { text.push_str(&format!("X-HRT-Operator: {marker}\r\n")); }
    if let Some(origin) = origin { text.push_str(&format!("Origin: {origin}\r\n")); }
    text.push_str(&format!("Content-Type: application/json\r\nContent-Length: {}\r\n\r\n", body.len()));
    let mut bytes = text.into_bytes();
    bytes.extend_from_slice(&body);
    bytes
}

fn authorized(addr: SocketAddr, token: &str, command: &Value) -> Vec<u8> {
    request_bytes(
        "POST", OPERATOR_PATH, &format!("127.0.0.1:{}", addr.port()),
        Some(token), Some("1"), None, serde_json::to_vec(command).unwrap(),
    )
}

#[test]
fn operator_resolve_released_reselects_only_explicitly_and_consumed_keeps_deduplication() {
    let mut world = OperatorWorld::new();
    world.device.script([ActScript::uncertain("synthetic lost receipt")]);
    let task = world.send_any("resolve-lifecycle");
    let original = world.host.any_task_stats(task);
    assert_eq!((original.consumed, original.quarantined, original.held), (0, 1, 0));
    let queued = world.host.any_task_quarantined(task);
    assert_eq!(queued.len(), 1);
    let member = queued[0];
    assert_eq!(member.reason, QuarantineReason::Uncertain);
    assert_eq!(events(&world.host, "tool.quarantined").len(), 1);
    assert_eq!(world.device.acts().len(), 1);

    let mut runtime = OperatorRuntime::start(&mut world.host, "operator-a", TOKEN.as_bytes().to_vec(), 0).expect("explicit operator runtime");
    let addr = runtime.local_addr();
    assert!(addr.ip().is_loopback() && addr.port() != 0, "ephemeral loopback listener: {addr}");
    assert_eq!(runtime.actor(), "operator-a");
    assert_eq!(runtime.endpoint(), format!("http://{addr}{OPERATOR_PATH}"));

    let stats = send_raw(&mut world.host, &mut runtime, &world.clock, authorized(addr, TOKEN, &json!({"op":"stats","task_scope":task.scope,"task_id":task.id})));
    assert_eq!(stats.status, 200, "{}", stats.raw);
    assert_eq!(stats.body["ok"], json!(true));
    assert_eq!(stats.body["operation"], json!("stats"));
    assert_eq!(stats.body["task_scope"], json!(task.scope));
    assert_eq!(stats.body["task_id"], json!(task.id));
    assert_eq!(stats.body["stats"]["consumed"], json!(0));
    assert_eq!(stats.body["stats"]["quarantined"], json!(1));
    assert_eq!(stats.body["stats"]["held"], json!(0));
    assert_eq!(stats.body["stats"]["last_active_us"], json!(original.last_active_us));

    let list = send_raw(&mut world.host, &mut runtime, &world.clock, authorized(addr, TOKEN, &json!({"op":"list"})));
    assert_eq!(list.status, 200, "{}", list.raw);
    assert_eq!(list.body["ok"], json!(true));
    assert_eq!(list.body["operation"], json!("list"));
    assert_eq!(list.body["count"], json!(1));
    let entry = &list.body["entries"][0];
    assert_eq!(entry["task_scope"], json!(task.scope));
    assert_eq!(entry["task_id"], json!(task.id));
    assert_eq!(entry["member_namespace"], json!(member.id.namespace));
    assert_eq!(entry["member_object"], json!(member.id.object));
    assert_eq!(entry["member_generation"], json!(member.id.generation));
    assert_eq!(entry["quarantine_reason"], json!("uncertain"));
    assert_eq!(entry["since_us"], json!(member.since_us));
    let accesses = events(&world.host, "operator.access");
    assert_eq!(accesses.len(), 2, "authorized reads are audited on the existing bus");
    assert_eq!(accesses[0]["actor"], json!("operator-a"));
    assert_eq!(accesses[0]["operation"], json!("stats"));
    assert_eq!(accesses[1]["operation"], json!("list"));

    let confirm = send_raw(&mut world.host, &mut runtime, &world.clock, authorized(addr, TOKEN, &json!({"op":"confirm","task_scope":task.scope,"task_id":task.id})));
    assert_eq!(confirm.status, 409, "{}", confirm.raw);
    assert_eq!(confirm.body["ok"], json!(false));
    assert_eq!(confirm.body["operation"], json!("confirm"));
    assert_eq!(confirm.body["error"], json!("Quarantined"));
    assert_eq!((world.host.any_task_stats(task).consumed, world.host.any_task_stats(task).quarantined, world.host.any_task_stats(task).held), (0, 1, 0));
    assert!(events(&world.host, "tool.task_confirmed").is_empty());
    let refusals = events(&world.host, "operator.refused");
    assert_eq!(refusals.len(), 1);
    assert_eq!(refusals[0]["actor"], json!("operator-a"));
    assert_eq!(refusals[0]["reason"], json!("Quarantined"));
    assert_eq!(refusals[0]["authenticated"], json!(true));
    assert_eq!(world.device.acts().len(), 1, "the refused confirmation did not act or replay");

    let resolve = send_raw(&mut world.host, &mut runtime, &world.clock, authorized(addr, TOKEN, &json!({
        "op":"resolve","task_scope":task.scope,"task_id":task.id,
        "member_namespace":member.id.namespace,"member_object":member.id.object,
        "member_generation":member.id.generation,"resolution":"released"
    })));
    assert_eq!(resolve.status, 200, "{}", resolve.raw);
    assert_eq!(resolve.body["ok"], json!(true));
    assert_eq!(resolve.body["operation"], json!("resolve"));
    assert_eq!(resolve.body["decision"], json!("QuarantineResolved"));
    assert_eq!(resolve.body["resolution"], json!("released"));
    let resolved_events = events(&world.host, "tool.quarantine_resolved");
    assert_eq!(resolved_events.len(), 1);
    assert_eq!(resolved_events[0]["actor"], json!("operator-a"));
    assert_eq!(resolved_events[0]["quarantine_reason"], json!("uncertain"));
    assert_eq!(resolved_events[0]["resolution"], json!("released"));
    assert_eq!(resolved_events[0]["since_us"], json!(member.since_us));
    assert!(world.host.any_quarantined().is_empty());
    assert_eq!(world.host.any_task_stats(task).quarantined, 0);
    assert_eq!(world.device.acts().len(), 1, "resolution itself never replays or sends an effect");

    // Only the next explicit invocation may select the released member again.
    let task_again = world.send_any("resolve-lifecycle");
    assert_eq!(task_again, task);
    let acts = world.device.acts();
    assert_eq!(acts.len(), 2, "one later explicit invocation produced exactly one new act");
    assert_eq!(acts[1].at, acts[0].at, "the released first member is eligible again");
    assert_eq!(world.host.any_task_stats(task).consumed, 1);
    assert_eq!(events(&world.host, "tool.quarantined").len(), 1, "no automatic retry quarantine");
    let audit_text = world.host.bus().snapshot(0).iter().map(|event| event.data.to_string()).collect::<Vec<_>>().join(" ");
    assert!(!audit_text.contains(TOKEN), "operator token never enters bus events");
    runtime.shutdown(&mut world.host);
    drop(runtime);

    // A Consumed resolution records the effect and keeps deduplication: the
    // next explicit call skips member 1 and selects member 2.
    let mut world = OperatorWorld::new();
    world.device.script([ActScript::uncertain("synthetic lost receipt")]);
    let task = world.send_any("consumed-lifecycle");
    let member = world.host.any_task_quarantined(task)[0];
    let mut runtime = OperatorRuntime::start(&mut world.host, "operator-a", TOKEN.as_bytes().to_vec(), 0).unwrap();
    let addr = runtime.local_addr();
    let resolve = send_raw(&mut world.host, &mut runtime, &world.clock, authorized(addr, TOKEN, &json!({
        "op":"resolve","task_scope":task.scope,"task_id":task.id,
        "member_namespace":member.id.namespace,"member_object":member.id.object,
        "member_generation":member.id.generation,"resolution":"consumed"
    })));
    assert_eq!(resolve.status, 200, "{}", resolve.raw);
    assert_eq!(resolve.body["decision"], json!("QuarantineResolved"));
    assert_eq!(resolve.body["resolution"], json!("consumed"));
    assert_eq!(world.host.any_task_stats(task).consumed, 1);
    assert_eq!(world.host.any_task_stats(task).quarantined, 0);
    assert_eq!(world.device.acts().len(), 1, "consumed resolution never replays");
    world.send_any("consumed-lifecycle");
    let acts = world.device.acts();
    assert_eq!(acts.len(), 2);
    assert_eq!(acts[1].at.as_ref().unwrap().x, 320.0, "consumed first member stayed deduplicated");
    assert_eq!(world.host.any_task_stats(task).consumed, 2);
    runtime.shutdown(&mut world.host);
}

#[test]
fn operator_release_reports_in_flight_then_releases_once_with_existing_event() {
    let mut world = OperatorWorld::new();
    world.device.hold_acts(true);
    let turn = world.turn();
    let now = world.clock.now();
    let call = world.host.signal_tool(
        "any", &turn,
        json!({"task":"held-lifecycle","count":1,"selector":{"ids":[1]}}), now + 1,
    );
    assert!(call.is_some());
    assert!(pump_until(&mut world, |world| world.device.held_tickets().len() == 1), "old action held");
    let task = world.task("held-lifecycle");
    assert_eq!((world.host.any_task_stats(task).consumed, world.host.any_task_stats(task).quarantined, world.host.any_task_stats(task).held), (0, 0, 1));
    assert_eq!(world.device.acts().len(), 1);
    let mut runtime = OperatorRuntime::start(&mut world.host, "operator-a", TOKEN.as_bytes().to_vec(), 0).unwrap();
    let addr = runtime.local_addr();

    let stats = send_raw(&mut world.host, &mut runtime, &world.clock, authorized(addr, TOKEN, &json!({"op":"stats","task_scope":task.scope,"task_id":task.id})));
    assert_eq!(stats.status, 200, "{}", stats.raw);
    assert_eq!(stats.body["stats"]["held"], json!(1));
    assert_eq!(stats.body["stats"]["consumed"], json!(0));
    let release = send_raw(&mut world.host, &mut runtime, &world.clock, authorized(addr, TOKEN, &json!({"op":"release","task_scope":task.scope,"task_id":task.id})));
    assert_eq!(release.status, 409, "{}", release.raw);
    assert_eq!(release.body["ok"], json!(false));
    assert_eq!(release.body["operation"], json!("release"));
    assert_eq!(release.body["error"], json!("InFlight"));
    let held = world.host.any_task_stats(task);
    assert_eq!((held.consumed, held.quarantined, held.held), (0, 0, 1), "refused release leaves the live lease untouched");
    assert!(events(&world.host, "tool.task_released").is_empty());
    assert_eq!(world.device.acts().len(), 1, "the refusal did not re-send the click");
    let refusals = events(&world.host, "operator.refused");
    assert_eq!(refusals.len(), 1);
    assert_eq!(refusals[0]["reason"], json!("InFlight"));
    assert_eq!(refusals[0]["actor"], json!("operator-a"));

    world.device.start_acts();
    assert!(pump_until(&mut world, |world| world.host.rounds().is_empty()), "the held synthetic click completes");
    assert_eq!(world.host.any_task_stats(task).consumed, 1);
    assert_eq!(world.host.any_task_stats(task).held, 0);
    assert_eq!(world.device.acts().len(), 1, "the rendered receipt does not replay the click");
    world.host.kernel_mut().fail(turn);

    let release = send_raw(&mut world.host, &mut runtime, &world.clock, authorized(addr, TOKEN, &json!({"op":"release","task_scope":task.scope,"task_id":task.id})));
    assert_eq!(release.status, 200, "{}", release.raw);
    assert_eq!(release.body["ok"], json!(true));
    assert_eq!(release.body["operation"], json!("release"));
    assert_eq!(release.body["decision"], json!("Released"));
    assert_eq!(release.body["consumed"], json!(1));
    assert_eq!(release.body["quarantined"], json!(0));
    assert_eq!(world.host.any_task_stats(task).consumed, 0);
    let released = events(&world.host, "tool.task_released");
    assert_eq!(released.len(), 1, "successful release emits the existing lifecycle event");
    assert_eq!(released[0]["actor"], json!("operator-a"));
    assert_eq!(released[0]["task_scope"], json!(task.scope));
    assert_eq!(released[0]["task_id"], json!(task.id));
    assert_eq!(released[0]["consumed"], json!(1));
    assert_eq!(released[0]["quarantined"], json!(0));
    let accesses = events(&world.host, "operator.access");
    assert!(accesses.iter().any(|event| event["operation"] == json!("release") && event["decision"] == json!("Released")));
    assert_eq!(world.device.acts().len(), 1, "release never sends or replays an effect");

    // A later explicit invocation is the only thing that acts again. The
    // recording device now answers normally instead of holding new acts.
    world.device.hold_acts(false);
    world.send_any("held-lifecycle");
    let acts = world.device.acts();
    assert_eq!(acts.len(), 2);
    assert_eq!(acts[1].at, acts[0].at);
    assert_eq!(events(&world.host, "tool.task_released").len(), 1);
    runtime.shutdown(&mut world.host);
}

#[test]
fn operator_rejects_bad_credentials_host_origin_schema_and_unknown_tasks_without_ledger_change() {
    let mut world = OperatorWorld::new();
    world.device.script([ActScript::uncertain("synthetic lost receipt")]);
    let task = world.send_any("auth-lifecycle");
    let baseline = world.host.any_task_stats(task);
    let baseline_member = world.host.any_quarantined();
    assert_eq!((baseline.consumed, baseline.quarantined, baseline.held), (0, 1, 0));
    assert_eq!(baseline_member.len(), 1);
    let mut runtime = OperatorRuntime::start(&mut world.host, "operator-a", TOKEN.as_bytes().to_vec(), 0).unwrap();
    let addr = runtime.local_addr();
    let loopback_host = format!("127.0.0.1:{}", addr.port());
    let unknown_id = task.id.wrapping_add(1);
    let unknown = json!({"op":"stats","task_scope":task.scope,"task_id":unknown_id});
    let known = json!({"op":"stats","task_scope":task.scope,"task_id":task.id});
    let loopback_origin = format!("http://{loopback_host}");
    let bad_json = b"not-json".to_vec();
    let mut oversized = vec![b' '; MAX_OPERATOR_BODY_BYTES + 1];
    oversized[0] = b'{';
    let cases: Vec<(Vec<u8>, u16, &str)> = vec![
        (request_bytes("POST", OPERATOR_PATH, &loopback_host, None, Some("1"), None, serde_json::to_vec(&known).unwrap()), 401, "Unauthorized"),
        (request_bytes("POST", OPERATOR_PATH, &loopback_host, Some(WRONG_TOKEN), Some("1"), None, serde_json::to_vec(&known).unwrap()), 401, "Unauthorized"),
        (request_bytes("POST", OPERATOR_PATH, &loopback_host, Some(TOKEN), None, None, serde_json::to_vec(&known).unwrap()), 403, "ForbiddenOperatorHeader"),
        (request_bytes("POST", OPERATOR_PATH, &format!("evil.example:{}", addr.port()), Some(TOKEN), Some("1"), None, serde_json::to_vec(&known).unwrap()), 403, "ForbiddenHost"),
        (request_bytes("POST", OPERATOR_PATH, &loopback_host, Some(TOKEN), Some("1"), Some(loopback_origin.as_str()), serde_json::to_vec(&known).unwrap()), 403, "OriginNotAllowed"),
        (request_bytes("POST", "/estop", &loopback_host, None, None, None, b"{}".to_vec()), 404, "NotFound"),
        (request_bytes("GET", OPERATOR_PATH, &loopback_host, None, None, None, Vec::new()), 405, "MethodNotAllowed"),
        (request_bytes("POST", OPERATOR_PATH, &loopback_host, Some(TOKEN), Some("1"), None, bad_json), 400, "InvalidRequest"),
        (request_bytes("POST", OPERATOR_PATH, &loopback_host, Some(TOKEN), Some("1"), None, serde_json::to_vec(&json!({"op":"delete","task_scope":task.scope,"task_id":task.id})).unwrap()), 400, "InvalidRequest"),
        (request_bytes("POST", OPERATOR_PATH, &loopback_host, Some(TOKEN), Some("1"), None, serde_json::to_vec(&json!({"op":"stats","task_scope":task.scope,"task_id":task.id,"actor":"forged"})).unwrap()), 400, "InvalidRequest"),
        (request_bytes("POST", OPERATOR_PATH, &loopback_host, Some(TOKEN), Some("1"), None, serde_json::to_vec(&unknown).unwrap()), 404, "UnknownTask"),
        (request_bytes("POST", OPERATOR_PATH, &loopback_host, Some(TOKEN), Some("1"), None, serde_json::to_vec(&json!({"op":"confirm","task_scope":task.scope,"task_id":unknown_id})).unwrap()), 409, "NothingToConfirm"),
        (request_bytes("POST", OPERATOR_PATH, &loopback_host, Some(TOKEN), Some("1"), None, serde_json::to_vec(&json!({"op":"release","task_scope":task.scope,"task_id":unknown_id})).unwrap()), 409, "NothingToRelease"),
        (request_bytes("POST", OPERATOR_PATH, &loopback_host, Some(TOKEN), Some("1"), None, serde_json::to_vec(&json!({"op":"resolve","task_scope":task.scope,"task_id":task.id,"member_namespace":baseline_member[0].1.id.namespace,"member_object":baseline_member[0].1.id.object.wrapping_add(7),"member_generation":baseline_member[0].1.id.generation,"resolution":"released"})).unwrap()), 409, "NotQuarantined"),
        (request_bytes("POST", OPERATOR_PATH, &loopback_host, Some(TOKEN), Some("1"), None, oversized), 413, "BodyTooLarge"),
    ];
    for (index, (raw, expected_status, expected_error)) in cases.into_iter().enumerate() {
        let reply = send_raw(&mut world.host, &mut runtime, &world.clock, raw);
        assert_eq!(reply.status, expected_status, "case {index}: {}", reply.raw);
        assert_eq!(reply.body["ok"], json!(false), "case {index}: {}", reply.raw);
        assert_eq!(reply.body["error"], json!(expected_error), "case {index}: {}", reply.raw);
        let stats = world.host.any_task_stats(task);
        assert_eq!((stats.consumed, stats.quarantined, stats.held), (baseline.consumed, baseline.quarantined, baseline.held), "case {index} changed stats");
        assert_eq!(stats.last_active_us, baseline.last_active_us, "case {index} changed activity");
        assert_eq!(world.host.any_quarantined(), baseline_member, "case {index} changed quarantine");
        assert_eq!(world.device.acts().len(), 1, "case {index} produced or replayed an effect");
        assert!(!world.host.is_estopped(), "case {index} never reused /estop semantics");
    }
    for name in ["tool.task_confirmed", "tool.task_released", "tool.quarantine_resolved"] {
        assert!(events(&world.host, name).is_empty(), "rejections must not emit success {name}");
    }
    let refusals = events(&world.host, "operator.refused");
    assert_eq!(refusals.len(), 14, "every well-framed rejection is audited exactly once; the oversized body is refused before audit");
    assert!(events(&world.host, "operator.access").is_empty(), "no rejected request is an authorized access");
    assert!(refusals.iter().all(|event| event.get("token").is_none() && event.get("authorization").is_none()));
    let audit_text = world.host.bus().snapshot(0).iter().map(|event| event.data.to_string()).collect::<Vec<_>>().join(" ");
    for secret in [TOKEN, WRONG_TOKEN] { assert!(!audit_text.contains(secret), "audit events never contain a token"); }
    runtime.shutdown(&mut world.host);
}

#[test]
fn operator_explicit_start_validates_token_file_and_actor() {
    let dir = std::env::temp_dir().join(format!("hrt-operator-token-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let good = dir.join("good.token");
    std::fs::write(&good, format!("{TOKEN}\n")).unwrap();
    assert_eq!(read_operator_token_file(&good).unwrap(), TOKEN.as_bytes());
    let short = dir.join("short.token");
    std::fs::write(&short, "too-short").unwrap();
    assert!(matches!(read_operator_token_file(&short), Err(OperatorStartError::InvalidToken)));
    let over = dir.join("over.token");
    std::fs::write(&over, "a".repeat(1025)).unwrap();
    assert!(matches!(read_operator_token_file(&over), Err(OperatorStartError::InvalidTokenFile(_))));
    let bad = std::env::temp_dir().join(format!("hrt-operator-missing-{}.token", std::process::id()));
    let _ = std::fs::remove_file(&bad);
    assert!(matches!(read_operator_token_file(&bad), Err(OperatorStartError::InvalidTokenFile(_))));
    let mut world = OperatorWorld::new();
    assert!(matches!(OperatorRuntime::start(&mut world.host, "not a valid actor", TOKEN.as_bytes().to_vec(), 0), Err(OperatorStartError::InvalidActor)));
    assert!(matches!(OperatorRuntime::start(&mut world.host, "operator-a", b"too-short".to_vec(), 0), Err(OperatorStartError::InvalidToken)));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn synthetic_host_without_explicit_operator_start_has_no_operator_audit_or_control_effect() {
    // Default live hr-host constructions do not call OperatorRuntime::start.
    // This Host shows the same normal AnyMatching quarantine remains intact
    // with no operator capability/route/audit activity until an explicit opt-in.
    let mut world = OperatorWorld::new();
    world.device.script([ActScript::uncertain("synthetic lost receipt")]);
    let task = world.send_any("default-off");
    assert_eq!((world.host.any_task_stats(task).consumed, world.host.any_task_stats(task).quarantined, world.host.any_task_stats(task).held), (0, 1, 0));
    assert_eq!(world.host.any_quarantined().len(), 1);
    assert_eq!(events(&world.host, "tool.quarantined").len(), 1);
    assert!(events(&world.host, "operator.access").is_empty());
    assert!(events(&world.host, "operator.refused").is_empty());
    assert_eq!(world.device.acts().len(), 1);
}

#[test]
fn hr_host_binary_rejects_partial_operator_opt_in_before_startup() {
    for arguments in [
        vec!["--operator-port", "0"],
        vec!["--operator-token-file", "unused.token"],
        vec!["--operator-actor", "operator-a"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_hr-host"))
            .args(arguments)
            .output()
            .expect("spawn real hr-host for option validation");
        assert_eq!(output.status.code(), Some(2), "partial opt-in is a typed config error");
        assert!(output.stdout.is_empty(), "no run or endpoint is announced for a refused opt-in");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("operator config error"), "{stderr}");
        assert!(!stderr.contains(TOKEN), "option error never contains the secret");
    }
}
