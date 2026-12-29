//! Compare three history policies at the same correction in a scripted stream.
//! Run with cargo run --offline --locked --example compare_context_policies.
use hyperreactor_kernel::{
    Rights, Ring,
    contract::config::Protocol,
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        testing::{RecordingDevice, perf},
    },
    obs::EventKind,
    transport::{
        ModelRequest, TransportEvent,
        testing::{ScriptedTransport, Step},
    },
    triggers::Event,
};
use serde_json::{Value, json};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

const ORDER: &str = "Order R7";
const DETAIL: &str = "Keep cartons upright. Use the east entrance.";
const OLD: &str = "Tentative pickup at dock 2.";
const NEW: &str = "Confirmed pickup at dock 5.";
const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Policy {
    Append,
    Summarize,
    Selective,
}

fn scripts(policy: Policy, notes: usize) -> ScriptedTransport {
    let reply = |text: &str| Step::Event(TransportEvent::TextDelta(text.into()));
    let done = || Step::Event(TransportEvent::Completed { usage: None });
    let mut correction = vec![reply("Update received. ")];
    // The edit acts on the four committed items from the first two rounds.
    // Each replacement is a fixed, human-written summary of the same input.
    let edit = match policy {
        Policy::Append => None,
        Policy::Summarize => {
            Some(json!([{"Edit":[4,"Order R7. Discard the tentative schedule."]}]))
        }
        Policy::Selective => {
            Some(json!([{"Keep":2},{"Edit":[2,"Discard the tentative schedule."]}]))
        }
    };
    if let Some(ops) = edit {
        correction.push(Step::Event(TransportEvent::FunctionArgsDone {
            name: "edit".into(),
            call_id: "correct".into(),
            arguments: ops.to_string(),
        }));
    }
    correction.extend([reply(NEW), done()]);
    let mut schedule = OLD.to_owned();
    for n in 0..notes {
        schedule.push_str(&format!(" Scan {n}: awaiting dispatch."));
    }
    ScriptedTransport::new(vec![
        vec![reply(&format!("{ORDER}. {DETAIL}")), done()],
        vec![reply(&schedule), done()],
        correction,
        vec![reply("Received."), done()],
    ])
}

// Fix the timestamp seen in each request. The wall clock only bounds the
// wait for the producer thread and the archive writer.
fn drive(host: &mut Host, clock: &ManualClock, done: impl Fn(&Host) -> bool) {
    let stop = host.stop_handle();
    let until = Instant::now() + TIMEOUT;
    loop {
        let seen = stop.generation();
        host.step(clock.now());
        if done(host) {
            return;
        }
        assert!(Instant::now() < until, "the scripted round did not settle");
        stop.wait(Some(Duration::from_millis(1)), seen);
        clock.advance(1);
    }
}

fn run(policy: Policy, notes: usize) -> (Vec<ModelRequest>, Vec<Value>) {
    let transport = Arc::new(scripts(policy, notes));
    let clock = Arc::new(ManualClock::new(1_000_000));
    let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
    deps.clock = clock.clone();
    deps.model = Some(transport.clone());
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    let mut host = Host::new(config, deps);
    drive(&mut host, &clock, |h| h.scene().observed);

    let mut trigger = perf::model_trigger(
        None,
        "board",
        Protocol::Functions,
        "script",
        vec![],
        1,
        "Read the next update.",
    );
    trigger.context.follow = true;
    trigger.input.tools.core = true;
    trigger.input.tools.tail.clear();
    trigger.output.free_text = true;
    let rights = Rights::FIRE | Rights::INFERENCE | Rights::RENEW | Rights::COMMIT;
    let handle = host
        .register(0, Ring::System, rights, Arc::new(trigger), clock.now())
        .unwrap();
    let mut heads = Vec::new();
    for round in 1..=4 {
        clock.set(1_000_000 + round * 1_000_000);
        let event = Event::ExternalChannel {
            channel: "board".into(),
        };
        assert_eq!(host.deliver(event, clock.now()), 1);
        drive(&mut host, &clock, |h| {
            h.rounds().is_empty() && h.llm_rounds().is_empty()
        });
        assert!(host.archive().await_writes(TIMEOUT));
        heads.push(host.archive().head(Some(handle)).unwrap());
    }
    let events = host.bus().snapshot(0);
    let commits: Vec<_> = events
        .iter()
        .filter(|e| e.trigger == Some(handle) && e.kind == EventKind::RoundCommitted)
        .collect();
    assert_eq!(commits.len(), 4);
    for commit in commits {
        assert_eq!(commit.data["branch"], true);
        assert_eq!(commit.data["cache_receipt"], false);
        assert!(commit.data["cache_hit_tokens"].is_null());
    }
    let mut requests = transport.requests();
    assert_eq!(requests.len(), 4);
    let next = requests.pop().unwrap().input;
    let before = &requests[2].input;
    // Re-open the earlier point after the correction. Its content must still
    // match the immutable prefix of the request that issued the edit.
    let original = host.archive().prefix(heads[1]).unwrap();
    assert_eq!(before.len(), 5);
    assert!(original.items().eq(before[..4].iter()));
    assert!(in_messages(&before[3..4], OLD));
    let updated = host.archive().prefix(heads[2]).unwrap();
    assert!(updated.items().eq(next[..next.len() - 1].iter()));
    if policy != Policy::Append {
        let call = next
            .iter()
            .find(|item| item["type"] == "function_call")
            .unwrap();
        let result = next
            .iter()
            .find(|item| item["type"] == "function_call_output")
            .unwrap();
        assert_eq!(call["name"], "edit");
        assert_eq!(call["call_id"], "correct");
        assert_eq!(result["call_id"], call["call_id"]);
        let receipt: Value = serde_json::from_str(result["output"].as_str().unwrap()).unwrap();
        assert_eq!(receipt["moved"], true);
    }
    (requests, next)
}

// Tool arguments may repeat an order number even when the actual summary
// omitted it. Count them for bytes, never as a retained user/assistant fact.
fn in_messages(input: &[Value], fact: &str) -> bool {
    input.iter().any(|item| {
        if !matches!(item["role"].as_str(), Some("user" | "assistant")) {
            return false;
        }
        match &item["content"] {
            Value::String(text) => text.contains(fact),
            Value::Array(parts) => parts.iter().any(|part| {
                part["text"]
                    .as_str()
                    .is_some_and(|text| text.contains(fact))
            }),
            _ => false,
        }
    })
}

fn compare(notes: usize) -> [usize; 3] {
    let mut baseline = None;
    [Policy::Append, Policy::Summarize, Policy::Selective].map(|policy| {
        let (requests, next) = run(policy, notes);
        assert_eq!(baseline.get_or_insert_with(|| requests.clone()), &requests);
        let retained = requests[2].input.iter().take(4).zip(&next)
            .take_while(|(a, b)| a == b).count();
        let bytes = serde_json::to_vec(&next).unwrap().len();
        let detail = in_messages(&next, DETAIL);
        let obsolete = in_messages(&next, OLD);
        assert!(in_messages(&next, ORDER) && in_messages(&next, NEW));
        assert_eq!(detail, policy != Policy::Summarize);
        assert_eq!(obsolete, policy == Policy::Append);
        assert_eq!(retained, match policy {
            Policy::Append => 4,
            Policy::Summarize => 0,
            Policy::Selective => 2,
        });
        println!(
            "notes={notes} policy={policy:?} input_json_bytes={bytes} \
             unchanged_history_items={retained} detail={detail} obsolete={obsolete} cached_tokens=unknown"
        );
        bytes
    })
}

fn main() {
    for notes in [0, 32] {
        compare(notes);
    }
}

#[test]
fn mentioning_a_fact_in_an_edit_is_not_enough_to_retain_it() {
    let input = [
        json!({"role": "user", "content": "Schedule updated."}),
        json!({"type":"function_call", "name":"edit", "arguments":ORDER}),
        json!({"type":"function_call_output", "output":ORDER}),
    ];
    assert!(!in_messages(&input, ORDER));
}

#[test]
fn the_same_selective_edit_has_overhead_and_can_remove_a_long_obsolete_tail() {
    let [short, _, edited_short] = compare(0);
    let [long, _, edited_long] = compare(32);
    assert!(short < edited_short);
    assert!(edited_long < long);
    assert_eq!(edited_short, edited_long);
}
