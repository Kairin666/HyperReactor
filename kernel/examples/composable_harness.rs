//! Run with and without an optional reaction while a draft is streaming.
//! No microphone, provider, browser or OS input. All routing belongs to Host.
use hyperreactor_kernel::{
    Handle, Rights, Ring,
    contract::{
        TriggerConfig,
        config::{EditOp, Protocol, RpmClass, SignalSpec, SourceKind},
    },
    entries::Access,
    host::{
        Host, HostDeps,
        config::{AdmissionConfig, HostConfig},
        program::{Body, EntrySpec, ProgramCtx, ProgramError, ProgramSpec},
        testing::{
            RecordingDevice,
            perf::{self, Probe, ProbeClock},
        },
    },
    obs::EventKind,
    programs::{Limits, Policy},
    transport::{CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent},
    triggers::{Event, RegisterError},
    voice::{VoiceAckKind, VoiceGate},
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

const EXCHANGE: [(&str, &str); 2] = [
    ("How far along is the draft?", "Still drafting."),
    ("Can I send another note?", "Yes, the inbox is open."),
];

// The script holds two streams open at explicit boundaries, without sleeps.
#[derive(Default)]
struct Script {
    draft: OnceLock<EventSink>,
    indicator: OnceLock<EventSink>,
    summary: Option<&'static str>,
    first_item: OnceLock<Value>,
}

impl ModelTransport for Script {
    fn stream_into(&self, request: ModelRequest, _: CancelToken, sink: EventSink) {
        let input = json!(request.input).to_string();
        if request.model != "input" {
            assert!(
                EXCHANGE
                    .iter()
                    .all(|(q, a)| !input.contains(q) && !input.contains(a))
            );
            assert!(self.summary.is_none_or(|text| !input.contains(text)));
        }
        match request.model.as_str() {
            "draft" => {
                assert!(sink.send(TransportEvent::TextDelta("Chapter one".into())));
                assert!(self.draft.set(sink).is_ok());
            }
            "peer" => {
                assert!(sink.send(TransportEvent::TextDelta("Still active.".into())));
                assert!(sink.send(TransportEvent::Completed { usage: None }));
            }
            "input" => {
                let item = request.input.last().unwrap();
                let data: Value =
                    serde_json::from_str(item["content"][0]["text"].as_str().unwrap()).unwrap();
                let id = data["voice_query"]["utterance_id"].as_u64().unwrap();
                let (question, answer) = EXCHANGE[id as usize - 1];
                assert_eq!(data["voice_query"]["text"], question);
                assert_eq!(
                    input.contains(EXCHANGE[0].1),
                    id == 2 && self.summary.is_none()
                );
                if let Some(summary) = self.summary {
                    if id == 1 {
                        assert!(!input.contains(summary));
                        self.first_item.set(request.input[0].clone()).unwrap();
                    } else {
                        // The first unit can be reused. The edited unit and
                        // the current input follow it, then the new query.
                        assert_eq!(request.input.len(), 4);
                        let fixed = self.first_item.get().unwrap();
                        assert_eq!(&request.input[0], fixed);
                        assert_eq!(
                            request.input[1],
                            json!({"role": "user", "content": summary})
                        );
                        assert_eq!(&request.input[2], fixed);
                        assert!(!input.contains(EXCHANGE[0].0));
                    }
                }
                assert!(sink.send(TransportEvent::TextDelta(answer.into())));
                assert!(sink.send(TransportEvent::Completed { usage: None }));
            }
            "indicator" => {
                assert!(sink.send(TransportEvent::FunctionArgsDone {
                    call_id: "indicator".into(),
                    name: "hold_key".into(),
                    arguments: json!({"text":"Shift"}).to_string(),
                }));
                assert!(self.indicator.set(sink).is_ok());
            }
            _ => panic!("unexpected model"),
        }
    }
}

fn coordinator(
    deliveries: Arc<Mutex<Vec<usize>>>,
    late_refused: Option<Arc<OnceLock<bool>>>,
) -> ProgramSpec {
    let limits = Limits {
        concurrency: 1.try_into().unwrap(),
        pending_per_trigger: 1.try_into().unwrap(),
        default: Policy::Ordered,
        rights: Rights::FIRE | Rights::RUN | Rights::SIGNAL,
    };
    let rights = limits.rights;
    ProgramSpec::new(17, limits).entry(EntrySpec {
        name: "relay".into(),
        access: Access::Exclusive,
        default: Policy::Ordered,
        rights,
        body: Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
            if ctx.sender().is_some() || ctx.args().is_some() {
                return Err("expected a payload-free host event".into());
            }
            let count = ctx
                .signal("highlight", Value::Null)
                .map_err(|e| format!("{e:?}"))?;
            deliveries.lock().unwrap().push(count);
            if let Some(refused) = &late_refused {
                // Keep this invocation live through the listener's first action.
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while !ctx.cancelled() {
                    if std::time::Instant::now() >= deadline {
                        return Err("relay was never cancelled".into());
                    }
                    std::thread::yield_now();
                }
                let late = ctx.signal("highlight", Value::Null);
                refused.set(late == Err(ProgramError::Cancelled)).unwrap();
            }
            Ok(())
        })),
    })
}

fn model(name: &str, tool: Option<&str>) -> TriggerConfig {
    let mut c = perf::model_trigger(None, name, Protocol::Functions, name, vec![], 1, name);
    c.input.tools.core = false;
    c.input.tools.tail = tool.into_iter().map(str::to_owned).collect();
    c.output.free_text = true;
    c
}

fn indicator() -> Arc<TriggerConfig> {
    let mut c = model("indicator", Some("hold_key"));
    c.source.kind = SourceKind::Signal;
    c.source.external = None;
    c.source.signal = Some(SignalSpec {
        name: "highlight".into(),
    });
    Arc::new(c)
}

fn revoke(host: &mut Host, handle: Handle) -> bool {
    host.kernel_mut()
        .revoke(None, handle, Rights::ALL, |_, _, _| true)
}

fn mount_reaction(host: &mut Host, now: u64) -> Result<(Handle, Handle), RegisterError> {
    let relay = host.register(
        2,
        Ring::Supervisor,
        Rights::FIRE | Rights::RUN | Rights::SIGNAL,
        Arc::new(perf::external_program(17, "relay", "reply-ready", None)),
        now,
    )?;
    let owner = host
        .register(
            3,
            Ring::Reactor,
            Rights::FIRE | Rights::INFERENCE | Rights::HID,
            indicator(),
            now,
        )
        .inspect_err(|_| {
            // The relay is the only handle acquired by this attempt.
            assert!(revoke(host, relay));
        })?;
    Ok((relay, owner))
}

#[derive(PartialEq)]
enum Mode {
    DraftOnly,
    UnloadListener,
    UnloadLayer,
}

fn run(mode: Mode, summary: Option<&'static str>) {
    let layered = mode != Mode::DraftOnly;
    let unload_layer = mode == Mode::UnloadLayer;
    let late_refused = unload_layer.then(|| Arc::new(OnceLock::new()));
    let script = Arc::new(Script {
        summary,
        ..Default::default()
    });
    let deliveries = Arc::new(Mutex::new(Vec::new()));
    let clock = Probe::new(true);
    let device = Arc::new(RecordingDevice::default());
    let mut deps = HostDeps::new(device.clone());
    deps.clock = Arc::new(ProbeClock(clock.clone()));
    deps.model = Some(script.clone());
    if layered {
        assert!(
            deps.programs
                .install(coordinator(deliveries.clone(), late_refused.clone()))
        );
    }
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    config.voice.enabled = true;
    config.concurrency.admission = Some(AdmissionConfig {
        voice_slots: 1,
        voice_rpm: 4,
        concurrency: 2 + usize::from(layered),
        ..Default::default()
    });
    let mut host = Host::new(config, deps);
    let until = |host: &mut Host, done: &dyn Fn(&Host) -> bool| {
        assert!(
            perf::drive_until(host, &clock, Duration::from_secs(5), done),
            "timeout: {:?}",
            host.bus().snapshot(0)
        );
    };
    let seen = |h: &Host, source, kind| {
        h.bus()
            .snapshot(0)
            .iter()
            .any(|e| e.trigger == Some(source) && e.kind == kind)
    };
    until(&mut host, &|h| h.scene().observed);
    let rights = Rights::FIRE | Rights::COMMIT | Rights::INFERENCE | Rights::RENEW;
    let draft = host
        .register(
            0,
            Ring::System,
            rights,
            Arc::new(model("draft", None)),
            clock.now_us(),
        )
        .unwrap();
    let mut input = model("input", None);
    input.context.follow = true;
    if let Some(summary) = summary {
        input.context.edit = vec![EditOp::Keep(1), EditOp::Edit(1, summary.into())];
    }
    input.source.external.as_mut().unwrap().channel = "voice".into();
    input.limits.budget.rpm_class = RpmClass::Voice;
    let inbox = host
        .register(1, Ring::Reactor, rights, Arc::new(input), clock.now_us())
        .unwrap();
    assert_eq!(
        host.deliver(
            Event::ExternalChannel {
                channel: "draft".into()
            },
            clock.now_us()
        ),
        1
    );
    until(&mut host, &|h| seen(h, draft, EventKind::RoundFirstToken));

    let mounted = layered.then(|| {
        // Force the second registration to fail while a peer owns slot 3.
        let peer = host
            .register(
                3,
                Ring::Reactor,
                rights,
                Arc::new(model("peer", None)),
                clock.now_us(),
            )
            .unwrap();
        assert_eq!(
            mount_reaction(&mut host, clock.now_us()),
            Err(RegisterError::Occupied)
        );
        let ready = Event::ExternalChannel {
            channel: "reply-ready".into(),
        };
        assert_eq!(
            host.deliver(ready, clock.now_us()),
            0,
            "a failed mount left a relay"
        );
        assert_eq!(
            host.deliver(
                Event::ExternalChannel {
                    channel: "peer".into()
                },
                clock.now_us()
            ),
            1
        );
        until(&mut host, &|h| seen(h, peer, EventKind::RoundCommitted));
        assert!(device.acts().is_empty());
        assert!(revoke(&mut host, peer));

        let (relay, owner) = mount_reaction(&mut host, clock.now_us()).unwrap();
        assert_ne!(owner, peer);
        assert!(host.allow_root(inbox, relay, "signal").is_err());
        assert_eq!(
            mount_reaction(&mut host, clock.now_us()),
            Err(RegisterError::Occupied)
        );
        (relay, owner)
    });
    let gate = VoiceGate::local();
    for id in 1..=2 {
        let now = clock.now_us();
        let query = |seq| {
            gate.query(seq, id, EXCHANGE[id as usize - 1].0, None, now)
                .unwrap()
        };
        let ack = host.voice_indication(query(id * 2), now);
        assert_eq!(ack.kind, VoiceAckKind::Accepted);
        assert!(ack.round.is_some());
        assert_eq!(
            host.voice_indication(query(id * 2 + 1), now).kind,
            VoiceAckKind::Duplicate
        );
        until(&mut host, &|h| {
            h.bus().snapshot(0).iter().any(|e| {
                e.kind == EventKind::RoundCommitted
                    && e.trigger == Some(inbox)
                    && e.round == ack.round
                    && e.data["branch"] == true
            })
        });
        #[cfg(all(test, feature = "sqlite"))]
        if id == 1 && summary.is_some() {
            // Read the source commit of the derived CachePoint, not just
            // the projected request seen by the transport.
            let head = host.archive().head(Some(inbox)).unwrap();
            let archive = host.harness_mut().archive_mut().unwrap();
            let source = archive.node(head).unwrap().unwrap().edited_from.unwrap();
            let original = archive.load(source).unwrap();
            let items: Vec<_> = original.items().collect();
            assert_eq!(items.len(), 2);
            assert_eq!(items[0], script.first_item.get().unwrap());
            assert_eq!(items[1]["content"][0]["text"], EXCHANGE[0].1);
        }
        // Only the application announces the commit. No transcript or model
        // text crosses from the input Trigger to the supervisor.
        let ready = Event::ExternalChannel {
            channel: "reply-ready".into(),
        };
        let active = mounted.filter(|_| id == 1 || !unload_layer);
        assert_eq!(
            host.deliver(ready, clock.now_us()),
            usize::from(active.is_some())
        );
        if let Some((relay, owner)) = active {
            until(&mut host, &|h| {
                h.programs_busy() == unload_layer && deliveries.lock().unwrap().len() == id as usize
            });
            if id == 1 {
                until(&mut host, &|h| seen(h, owner, EventKind::EffectApplied));
                let round = host
                    .llm_rounds()
                    .iter()
                    .find(|r| r.source == owner)
                    .unwrap()
                    .id;
                assert!(revoke(&mut host, owner));
                if unload_layer {
                    assert!(revoke(&mut host, relay));
                }
                until(&mut host, &|h| {
                    !h.programs_busy()
                        && seen(h, owner, EventKind::RoundAborted)
                        && h.bus().snapshot(0).iter().any(|e| {
                            e.kind.as_str() == "input.released"
                                && e.round == Some(round.get())
                                && e.data["requested"]
                                    == json!({"keys":["Shift"], "buttons":[], "all":false})
                        })
                });
            }
        }
        assert_eq!(host.llm_rounds().len(), 1);
        assert_eq!(host.llm_rounds()[0].source, draft);
        assert!(!host.llm_rounds()[0].cancel.is_cancelled());
    }
    assert_eq!(device.acts().len(), usize::from(layered));
    if let Some(refused) = late_refused {
        assert_eq!(refused.get(), Some(&true));
        assert_eq!(*deliveries.lock().unwrap(), [1]);
        let (relay, owner) = mounted.unwrap();
        let events = host.bus().snapshot(0);
        let mut ends = events
            .iter()
            .filter(|e| e.kind == EventKind::ProgramFinished && e.trigger == Some(relay));
        let end = ends.next().unwrap();
        assert_eq!(end.data["status"], "cancelled");
        assert_eq!(end.data["confirmed"], true);
        assert!(ends.next().is_none());

        // Only the Triggers were unloaded. The program revision stays reusable.
        let (new_relay, new_owner) = mount_reaction(&mut host, clock.now_us()).unwrap();
        for (old, new) in [(owner, new_owner), (relay, new_relay)] {
            assert!(!revoke(&mut host, old));
            assert!(host.kernel().permits(new, Rights::FIRE));
            assert!(revoke(&mut host, new));
        }
    } else if layered {
        assert_eq!(*deliveries.lock().unwrap(), [1, 0]);
        let finished = host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|e| e.kind == EventKind::ProgramFinished && e.data["status"] == "finished")
            .count();
        assert_eq!(finished, 2);
    }
    let sink = script.draft.get().unwrap();
    assert!(sink.send(TransportEvent::TextDelta(" and chapter two.".into())));
    assert!(sink.send(TransportEvent::Completed { usage: None }));
    until(&mut host, &|h| h.rounds().is_empty());
    assert!(seen(&host, draft, EventKind::RoundCommitted));
    let replies = host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|e| e.kind == EventKind::RoundCommitted && e.trigger == Some(inbox))
        .count();
    assert_eq!(replies, EXCHANGE.len());
    println!(
        "layered={layered} replies={replies} deliveries={:?} draft=committed",
        deliveries.lock().unwrap()
    );
    host.shutdown();
}

fn main() {
    run(Mode::DraftOnly, None);
    run(Mode::UnloadListener, None);
}

#[test]
fn draft_with_and_without_reactions() {
    main();
}

#[test]
fn edit_inbox_history_while_drafting() {
    run(Mode::UnloadListener, Some("The draft is in progress."));
}

#[test]
fn unload_both_reactions_while_drafting() {
    run(Mode::UnloadLayer, None);
}
