//! A real program Trigger drives only the bundled synthetic desktop over stdio.
use hyperreactor_kernel::{
    Rights, Ring,
    adapter::{Device, StdioAdapter},
    contract::{
        TriggerConfig,
        config::{ExternalSpec, ProgramRef, RenewMode, RpmClass, SourceKind, TargetKind},
    },
    entries::Access,
    host::{
        Clock, Host, HostDeps, MonotonicClock,
        config::HostConfig,
        program::{Body, EntrySpec, ProgramCtx, ProgramSpec},
    },
    input::Button,
    obs::EventKind,
    programs::{Limits, Policy},
    security::{Mode, Rule},
    tools::{Action, Status},
    triggers::Event,
};
use serde_json::json;
use std::{path::Path, sync::Arc, time::Duration};

fn drag(ctx: &mut ProgramCtx) -> Result<(), String> {
    // "click" is absent from hello.ops. A rejected request must stay local
    // and must not poison the following supported actions.
    if !matches!(ctx.act(Action::Click { x: 5, y: 5 }), Ok(Status::Failed)) {
        return Err("expected a capability refusal".into());
    }
    for action in [
        Action::Move {
            x: 31,
            y: 43,
            restore: false,
        },
        // Tap Delete explicitly. It must not be released again with Shift.
        Action::HoldKey { code: 0x2e },
        Action::KeyUp { code: 0x2e },
        Action::HoldKey { code: 0x10 },
        Action::HoldButton {
            button: Button::Left,
        },
        Action::Move {
            x: 130,
            y: 95,
            restore: false,
        },
    ] {
        let status = ctx.act(action).map_err(|e| format!("{e:?}"))?;
        if status != Status::Success {
            return Err(format!("unexpected status: {status:?}"));
        }
    }
    // The round owns both inputs. Leave them to normal Host cleanup.
    Ok(())
}

fn main() {
    run(false);
    run(true);
}

fn run(blur: bool) {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../desktop/adapter.mjs");
    let mut argv = vec![script.into_os_string()];
    if blur {
        argv.push("--blur-on-drag".into());
    }
    let clock = Arc::new(MonotonicClock::new());
    let device = Arc::new(StdioAdapter::spawn("node", &argv, clock.now_us()).unwrap());
    assert_eq!(device.caps().device, "synthetic-desktop");
    let mut deps = HostDeps::new(device.clone());
    deps.clock = clock.clone();
    let rights = Rights::FIRE | Rights::RUN | Rights::HID | Rights::COMMIT;
    let limits = Limits {
        concurrency: 1.try_into().unwrap(),
        pending_per_trigger: 1.try_into().unwrap(),
        default: Policy::Ordered,
        rights,
    };
    deps.programs
        .install(ProgramSpec::new(1, limits).entry(EntrySpec {
            name: "drag".into(),
            access: Access::Exclusive,
            default: Policy::Ordered,
            rights,
            body: Body::Thread(Arc::new(drag)),
        }));
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    // HoldButton uses click policy. This isolated synthetic surface has no DOM element.
    config
        .security
        .policy
        .set(Rule::UnidentifiedTarget, Mode::Off);
    let mut host = Host::new(config, deps);
    let mut trigger = TriggerConfig::default();
    trigger.source.kind = SourceKind::External;
    trigger.source.external = Some(ExternalSpec {
        channel: "demo".into(),
    });
    trigger.target.kind = TargetKind::Program;
    trigger.target.program = Some(ProgramRef {
        id: 1,
        version: None,
        function: "drag".into(),
    });
    trigger.limits.budget.rpm_class = RpmClass::Shared;
    trigger.limits.max_fires = Some(1);
    trigger.lifecycle.renew_mode = RenewMode::Once;
    host.register(0, Ring::Reactor, rights, Arc::new(trigger), clock.now_us())
        .unwrap();

    let until = |host: &mut Host, ready: fn(&Host) -> bool| {
        let deadline = clock.now_us() + 10_000_000;
        while !ready(host) {
            assert!(
                clock.now_us() < deadline,
                "timeout: {:?}",
                host.bus().snapshot(0)
            );
            host.step(clock.now_us());
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    until(&mut host, |h| h.scene().observed);
    assert!(host.scene().foreground);
    let event = Event::ExternalChannel {
        channel: "demo".into(),
    };
    assert_eq!(host.deliver(event, clock.now_us()), 1);
    until(&mut host, |h| {
        !h.programs_busy()
            && h.bus()
                .snapshot(0)
                .iter()
                .any(|e| e.kind.as_str() == "input.released")
    });
    let events = host.bus().snapshot(0);
    let refused: Vec<_> = events
        .iter()
        .filter(|e| e.kind == EventKind::EffectRejected)
        .collect();
    assert_eq!(refused.len(), 1, "{events:?}");
    assert_eq!(refused[0].data["op"], "click");
    assert!(
        refused[0].data["reason"]
            .as_str()
            .unwrap()
            .contains("unsupported")
    );
    assert!(refused[0].data.get("ticket").is_none());
    assert_eq!(
        events
            .iter()
            .filter(|e| e.kind == EventKind::EffectDispatched)
            .count(),
        6
    );
    let applied: Vec<_> = events
        .iter()
        .filter(|e| e.kind == EventKind::EffectApplied)
        .collect();
    assert_eq!(applied.len(), 6, "{events:?}");
    assert_eq!(applied[0].data["reason"], "pointer=-993,123");
    assert_eq!(applied[1].data["op"], "hold_key");
    assert_eq!(applied[2].data["op"], "key_up");
    assert_eq!(applied[5].data["reason"], "pointer=-894,175");
    let cleanup = events
        .iter()
        .find(|e| e.kind.as_str() == "input.released")
        .unwrap();
    assert_eq!(host.scene().foreground, !blur);
    if blur {
        // The device released both on blur before Host's cleanup arrived.
        assert_eq!(host.scene().epoch, 2);
        assert_eq!(cleanup.data["released"], json!([]));
    } else {
        assert_eq!(
            cleanup.data["released"],
            json!(["key:Shift", "button:left"])
        );
    }
    assert!(cleanup.round.is_some() && applied.iter().all(|e| e.round == cleanup.round));
    assert_eq!(cleanup.round, refused[0].round);
    assert!(
        events
            .iter()
            .any(|e| e.round == cleanup.round && e.kind == EventKind::RoundFinished)
    );
    println!(
        "synthetic desktop: blur={blur}, click refused locally, 6 applied, cleanup={}",
        cleanup.data["released"]
    );
    drop(host);
    device.shutdown();
}
