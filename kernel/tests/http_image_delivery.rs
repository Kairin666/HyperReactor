//! Integration check for late image encoding, independent of external APIs.
//! Gate the first HTTP lane before serialization, replace the live feed, then
//! inspect both real HTTP request bodies, including the committed prefix.
use hyperreactor_kernel::{
    Rights, Ring,
    contract::config::Protocol,
    host::{
        Host, HostDeps, ManualClock,
        assembly::PreparedImage,
        config::HostConfig,
        testing::{RecordingDevice, perf},
    },
    media::frame::Annotation,
    transport::{
        HttpBackend, HttpFailure, HttpRequest, HttpTransport, LaneLimits, ModelCapabilities, ModelRoute,
        ModelRouter, ProviderConfig,
    },
    triggers::Event,
};
use serde_json::Value;
use std::{
    io::{Cursor, Read},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

const WAIT: Duration = Duration::from_secs(15);
const NOW: u64 = 1_000_000;
const OLD: &str = "data:image/jpeg;base64,AQIDBAUG";
const NEW: &str = "url:新图/\"quoted\"\\end";

// Record only the destination and the body. Never copy the authorization header.
struct Recorder(mpsc::Sender<(String, Value)>);
impl HttpBackend for Recorder {
    fn open(&self, request: &HttpRequest) -> Result<Box<dyn Read + 'static>, HttpFailure> {
        self.0
            .send((request.url.clone(), serde_json::from_str(&request.body).unwrap()))
            .unwrap();
        let done = b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":12,\"output_tokens\":0}}}\n\n";
        Ok(Box::new(Cursor::new(done)))
    }
    fn direct_connect_us(&self) -> Option<u64> {
        Some(18_000)
    }
    fn interrupt(&self) {}
}

fn image(url: &str, label: &str) -> PreparedImage {
    PreparedImage {
        url: url.into(),
        width: 32,
        height: 32,
        captured_us: NOW,
        pinned: false,
        annotations: vec![Annotation {
            kind: "overlay".into(),
            label: label.into(),
            bbox: None,
            clickable: false,
        }],
    }
}

fn drive_until(host: &mut Host, ready: impl Fn(&Host) -> bool) {
    let deadline = Instant::now() + WAIT;
    let stop = host.stop_handle();
    while !ready(host) {
        let seen = stop.generation();
        host.step(NOW);
        if ready(host) {
            break;
        }
        assert!(Instant::now() < deadline, "host did not settle");
        stop.wait(Some(Duration::from_millis(2)), seen);
    }
}

fn urls_and_labels(request: &Value) -> Vec<(&str, &str)> {
    let mut found = Vec::new();
    for item in request["input"].as_array().unwrap() {
        let Some(parts) = item["content"].as_array() else {
            continue;
        };
        for (i, part) in parts.iter().enumerate() {
            if part["type"] == "input_image" {
                let note = parts[i + 1]["text"].as_str().expect("annotation");
                found.push((part["image_url"].as_str().unwrap(), note));
            }
        }
    }
    found
}

struct GatedHttp {
    host: Host,
    http: HttpTransport,
    bodies: mpsc::Receiver<(String, Value)>,
    reserved: mpsc::Receiver<()>,
    resume: mpsc::Sender<()>,
}

fn gated_http(limits: LaneLimits) -> GatedHttp {
    let (posts, bodies) = mpsc::channel();
    let (entered, reserved) = mpsc::channel();
    let (resume, gate) = mpsc::channel();
    let gate = Mutex::new(Some(gate));
    let provider = ProviderConfig {
        name: "record".into(),
        endpoint: "offline".into(),
        ..ProviderConfig::deepseek_official()
    };
    let http = HttpTransport::with_backend(
        provider.clone(),
        "offline",
        Arc::new(move || {
            if let Some(first) = gate.lock().unwrap().take() {
                entered.send(()).unwrap();
                first.recv_timeout(WAIT).expect("the host must return before HTTP encoding");
            }
            Box::new(Recorder(posts.clone()))
        }),
    )
    .with_lane_limits(limits);
    let router =
        ModelRouter::new(vec![ModelRoute::new(provider, ModelCapabilities::all(), Arc::new(http.clone()))]);
    let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
    deps.model = Some(Arc::new(router));
    deps.clock = Arc::new(ManualClock::new(NOW));
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    let mut host = Host::new(config, deps);
    drive_until(&mut host, |h| h.scene().observed);
    GatedHttp { host, http, bodies, reserved, resume }
}

#[cfg(feature = "browser-host")]
#[test]
fn deepseek_preset_delivers_a_real_jpeg_to_the_responses_request_offline() {
    use hyperreactor_kernel::{
        adapter::base64_encode, host::config::ResolvedModel, media::codec::encode_jpeg,
    };

    let (mut config, resolved) = HostConfig::check(
        r#"{
            "device": {"url": "page.html"},
            "model": {
                "kind": "http", "provider": "deepseek-official",
                "model": "deepseek-flash", "key_env": "HRT_OFFLINE_FIXTURE"
            }
        }"#,
        NOW,
    )
    .unwrap();
    let Some(ResolvedModel::Http { provider, model, .. }) = resolved.model else {
        panic!("expected an HTTP preset");
    };
    assert_eq!(provider.name, "deepseek-official");
    // Leave the configured endpoint intact. The only backend is an in-memory
    // recorder, so no credential is loaded and no connection can be opened.
    let (posts, received) = mpsc::channel();
    let http = HttpTransport::with_backend(
        provider,
        "offline",
        Arc::new(move || Box::new(Recorder(posts.clone()))),
    );
    let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
    deps.model = Some(Arc::new(http));
    deps.clock = Arc::new(ManualClock::new(NOW));
    config.tools.enabled = false;
    let mut host = Host::new(config, deps);
    drive_until(&mut host, |h| h.scene().observed);
    let trigger = perf::model_trigger(
        None,
        "screen",
        Protocol::Functions,
        &model,
        vec![perf::latest_feed(0)],
        1,
        "look",
    );
    let handle = host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), NOW)
        .unwrap();
    let jpeg = encode_jpeg(&[170; 32 * 32 * 4], 32, 32, 85).unwrap();
    let url = format!("data:image/jpeg;base64,{}", base64_encode(&jpeg));
    host.staged_for_mut(handle)
        .unwrap()
        .install(perf::staged_block(vec![image(&url, "sample")], NOW));
    let event = Event::ExternalChannel { channel: "screen".into() };
    assert_eq!(host.deliver(event, NOW), 1);
    drive_until(&mut host, |h| {
        h.rounds().is_empty() && h.llm_rounds().is_empty()
    });

    let (endpoint, body) = received.recv_timeout(WAIT).unwrap();
    assert_eq!(endpoint, "https://api.deepseek.com/responses");
    assert_eq!(body["model"], "deepseek-flash");
    assert_eq!(body["stream"], true);
    let images = urls_and_labels(&body);
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].0, url);
    assert!(images[0].1.contains("sample"));
    assert!(body["input"].as_array().unwrap().iter().any(|item| {
        item["role"] == "user"
            && item["content"].as_array().is_some_and(|parts| {
                parts.iter().any(|part| part["type"] == "input_image")
            })
    }));
    assert!(received.try_recv().is_err());
    host.shutdown();
}

#[test]
fn http_round_keeps_surviving_snapshot_and_commits_annotations_in_order() {
    let GatedHttp { mut host, bodies, reserved, resume, .. } = gated_http(LaneLimits::default());
    let mut trigger = perf::model_trigger(
        None,
        "test",
        Protocol::Functions,
        "model",
        vec![perf::latest_feed(0)],
        1,
        "look",
    );
    trigger.inference.provider = Some("record".into());
    trigger.context.follow = true;
    trigger.capture.budget.max_bytes = Some((2 * OLD.len()) as u64);
    let handle = host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), NOW)
        .unwrap();
    let event = || Event::ExternalChannel {
        channel: "test".into(),
    };
    let settled = |h: &Host| h.rounds().is_empty() && h.llm_rounds().is_empty();

    host.staged_for_mut(handle)
        .unwrap()
        .install(perf::staged_block(
            vec![
                image("drop-me", "discarded"),
                image(OLD, "first-copy"),
                image(OLD, "second-copy"),
            ],
            NOW,
        ));
    assert_eq!(host.deliver(event(), NOW), 1);
    host.staged_for_mut(handle)
        .unwrap()
        .install(perf::staged_block(vec![image(NEW, "replacement")], NOW));
    reserved.recv_timeout(WAIT).unwrap();
    resume.send(()).unwrap();
    drive_until(&mut host, settled);
    let (_, first) = bodies.recv_timeout(WAIT).unwrap();
    let before = urls_and_labels(&first);
    assert_eq!(before.len(), 2);
    assert_eq!([before[0].0, before[1].0], [OLD, OLD]);
    assert!(before[0].1.contains("first-copy"));
    assert!(before[1].1.contains("second-copy"));
    assert!(!first.to_string().contains("discarded"));

    assert_eq!(host.deliver(event(), NOW), 1);
    drive_until(&mut host, settled);
    let (_, second) = bodies.recv_timeout(WAIT).unwrap();
    let after = urls_and_labels(&second);
    assert_eq!(after.len(), 3);
    assert_eq!(&after[..2], before.as_slice());
    assert_eq!(after[2].0, NEW);
    assert!(after[2].1.contains("replacement"));
    assert!(bodies.try_recv().is_err());
    host.shutdown();
}

#[test]
fn cancelling_a_contending_image_round_only_aborts_that_trigger() {
    use hyperreactor_kernel::{host::llm, obs::EventKind};

    let GatedHttp {
        mut host,
        http,
        bodies,
        reserved,
        resume,
    } = gated_http(LaneLimits {
        max_lanes: 1,
        acquire_timeout: WAIT,
        ..LaneLimits::default()
    });
    let mut register = |slot, channel: &str, url: &str| {
        let mut trigger = perf::model_trigger(
            None,
            channel,
            Protocol::Functions,
            "model",
            vec![perf::latest_feed(0)],
            1,
            "look",
        );
        trigger.inference.provider = Some("record".into());
        let handle = host
            .register(slot, Ring::Reactor, Rights::ALL, Arc::new(trigger), NOW)
            .unwrap();
        host.staged_for_mut(handle)
            .unwrap()
            .install(perf::staged_block(vec![image(url, channel)], NOW));
        handle
    };
    let first = register(0, "first", OLD);
    let second = register(1, "second", NEW);
    let event = |channel: &str| Event::ExternalChannel {
        channel: channel.into(),
    };
    assert_eq!(host.deliver(event("first"), NOW), 1);
    reserved.recv_timeout(WAIT).unwrap();
    assert_eq!(host.deliver(event("second"), NOW), 1);
    drive_until(&mut host, |_| http.stats().requests == 2);
    let waiting = host
        .llm_rounds()
        .iter()
        .find(|r| r.source == second)
        .unwrap();
    let (id, cancel) = (waiting.id, waiting.cancel.clone());
    llm::cancel_round(&mut host, id, "withdraw image", NOW);
    let acknowledged = cancel.wait_acknowledged(Duration::from_secs(2));
    let held = http.stats();
    resume.send(()).unwrap();
    drive_until(&mut host, |h| {
        h.rounds().is_empty() && h.llm_rounds().is_empty()
    });
    assert!(acknowledged && cancel.is_cancelled());
    assert_eq!((held.lanes_created, held.cancelled), (0, 1));
    assert!(http.wait_quiescent(WAIT));
    let stats = http.stats();
    assert_eq!((stats.completed, stats.cancelled, stats.failed), (1, 1, 0));
    let (_, sent) = bodies.recv_timeout(WAIT).unwrap();
    let images = urls_and_labels(&sent);
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].0, OLD);
    assert!(images[0].1.contains("first"));
    assert!(
        bodies.try_recv().is_err(),
        "the cancelled image reached the backend"
    );
    let events = host.bus().snapshot(0);
    let count = |trigger, kind| {
        events
            .iter()
            .filter(|e| e.trigger == Some(trigger) && e.kind == kind)
            .count()
    };
    assert_eq!(count(first, EventKind::RoundCommitted), 1);
    assert_eq!(count(first, EventKind::RoundAborted), 0);
    assert_eq!(count(second, EventKind::RoundAborted), 1);
    assert_eq!(count(second, EventKind::RoundCommitted), 0);
    host.shutdown();
}

#[test]
fn direct_handshake_estimate_reaches_the_next_timing_block_only_after_warming() {
    use hyperreactor_kernel::contract::config::{BlockKind, BlockSpec};
    let (posts, bodies) = mpsc::channel();
    let provider = ProviderConfig {
        name: "record".into(),
        endpoint: "https://offline.invalid/".into(),
        ..ProviderConfig::deepseek_official()
    };
    let http = HttpTransport::with_backend(
        provider, "offline", Arc::new(move || Box::new(Recorder(posts.clone()))),
    );
    let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
    deps.model = Some(Arc::new(http));
    deps.clock = Arc::new(ManualClock::new(NOW));
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    let mut host = Host::new(config, deps);
    drive_until(&mut host, |h| h.scene().observed);
    let mut trigger = perf::model_trigger(None, "test", Protocol::Functions, "model", vec![], 1, "look");
    trigger.inference.provider = Some("record".into());
    trigger.input.blocks.push(BlockSpec { kind: BlockKind::Timing, ..Default::default() });
    host.register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), NOW).unwrap();
    for n in 0..=20 {
        assert_eq!(host.deliver(Event::ExternalChannel { channel: "test".into() }, NOW), 1);
        drive_until(&mut host, |h| h.rounds().is_empty() && h.llm_rounds().is_empty());
        let (_, body) = bodies.recv_timeout(WAIT).unwrap();
        assert_eq!(body["input"].to_string().contains("net_rtt_est=9000/9000us"), n == 20);
    }
    let events = host.bus().snapshot(0);
    let timeline = events.iter().find(|event|
        event.kind == hyperreactor_kernel::obs::EventKind::Other("round.timeline".to_owned())
    ).unwrap();
    assert_eq!(timeline.data["direct_connect_us"], 18_000);
    assert_eq!(timeline.data["assumed_handshake_rtts"], 2);
    assert_eq!(timeline.data["net_rtt_estimate_us"], 9_000);
    host.shutdown();
}
