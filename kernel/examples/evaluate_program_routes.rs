//! Evaluate two fixed program proposals on a disposable Host. The driver sends
//! only measurements. Labels, splits and the adoption rule stay with the judge.
//! Run with cargo run --offline --locked --no-default-features --example evaluate_program_routes.

use hyperreactor_kernel::{
    Handle, Rights, Ring,
    contract::{
        ConfigVersion,
        config::{SignalSpec, SourceKind},
    },
    entries::Access,
    host::{
        Host, HostDeps,
        config::HostConfig,
        program::{Body, EntrySpec, ProgramCtx, ProgramSpec},
        testing::{
            RecordingDevice,
            perf::{self, Probe, ProbeClock},
        },
    },
    obs::EventKind,
    programs::{Limits, Policy},
    triggers::{Event, ReplaceError},
};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const DRIVER: u64 = 10;
const ENTRY: &str = "classify";
const LIMIT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Route {
    id: u64,
    pin: u64,
}

const ORIGINAL: Route = Route { id: 11, pin: 2 };
const SENSITIVE: Route = Route { id: 12, pin: 5 };
const CONTRAST: Route = Route { id: 13, pin: 3 };

// Synthetic change detector. Each pair is (foreground change, background noise).
type Reading = (u8, u8);
type Case = (Reading, bool);
const CALIBRATION: [Case; 4] = [
    ((2, 1), false),
    ((5, 1), true),
    ((3, 2), false),
    ((9, 2), true),
];
// Each proposal has its own previously unused validation set. Never give
// an entry the label, the partition or the other arm's decision.
const TRIALS: [(Route, [Case; 4]); 2] = [
    (
        SENSITIVE,
        [
            ((6, 5), false),
            ((10, 3), true),
            ((7, 6), false),
            ((1, 0), false),
        ],
    ),
    (
        CONTRAST,
        [
            ((5, 4), false),
            ((7, 3), true),
            ((4, 3), false),
            ((11, 5), true),
        ],
    ),
];

fn program(id: u64, version: u64, name: &str, rights: Rights, body: Body) -> ProgramSpec {
    let one = 1.try_into().unwrap();
    let limits = Limits {
        concurrency: one,
        pending_per_trigger: one,
        default: Policy::Ordered,
        rights,
    };
    ProgramSpec::new(id, limits)
        .with_version(version)
        .entry(EntrySpec {
            name: name.into(),
            access: Access::Exclusive,
            default: Policy::Ordered,
            rights,
            body,
        })
}

#[derive(Default)]
struct Exchange {
    input: Option<(Handle, Reading)>,
    answer: Option<(Route, bool)>,
}

struct Trial {
    host: Host,
    clock: Arc<Probe>,
    worker: Handle,
    driver: Handle,
    slot: Arc<Mutex<Exchange>>,
}

impl Trial {
    fn new() -> Self {
        let clock = Probe::new(true);
        let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
        deps.clock = Arc::new(ProbeClock(clock.clone()));
        let worker_rights = Rights::FIRE | Rights::RUN | Rights::COMMIT;
        let driver_rights = worker_rights | Rights::SIGNAL;
        let slot = Arc::new(Mutex::new(Exchange::default()));
        let shared = slot.clone();
        let ask = Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
            let (worker, reading) = shared.lock().unwrap().input.take().ok_or("missing input")?;
            let reply = ctx
                .call_and_wait(worker, json!(reading))
                .map_err(|e| format!("{e:?}"))?;
            let (id, pin, alert) = serde_json::from_value(reply).map_err(|e| format!("{e}"))?;
            shared.lock().unwrap().answer = Some((Route { id, pin }, alert));
            Ok(())
        }));
        assert!(
            deps.programs
                .install(program(DRIVER, 1, "ask", driver_rights, ask))
        );

        for (route, decide) in [
            (ORIGINAL, (|value, _| value >= 8) as fn(u8, u8) -> bool),
            (SENSITIVE, |value, _| value >= 4),
            (CONTRAST, |value, noise| value.saturating_sub(noise) >= 4),
        ] {
            let classify = Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
                let args = ctx.args().ok_or("missing reading")?;
                let (value, noise): Reading =
                    serde_json::from_value(args.clone()).map_err(|e| format!("{e}"))?;
                ctx.reply(json!([route.id, route.pin, decide(value, noise)]));
                Ok(())
            }));
            assert!(deps.programs.install(program(
                route.id,
                route.pin,
                ENTRY,
                worker_rights,
                classify
            )));
        }
        let mut config = HostConfig::default();
        config.tools.enabled = false;
        config.concurrency.slots = 2;
        let mut host = Host::new(config, deps);
        let now = clock.now_us();
        let caller = perf::external_program(DRIVER, "ask", "measure", None);
        let driver = host
            .register(0, Ring::Supervisor, driver_rights, Arc::new(caller), now)
            .unwrap();
        let mut target = perf::external_program(ORIGINAL.id, ENTRY, "", None);
        target.source.kind = SourceKind::Signal;
        target.source.external = None;
        target.source.signal = Some(SignalSpec { name: "*".into() });
        target.target.program.as_mut().unwrap().version = Some(ORIGINAL.pin);
        let worker = host
            .register(1, Ring::Reactor, worker_rights, Arc::new(target), now)
            .unwrap();
        for route in [ORIGINAL, SENSITIVE, CONTRAST] {
            let entry = host.kernel().resolve(route.id, ENTRY).unwrap();
            assert!(host.kernel_mut().set_call_grant(driver, entry, true));
        }
        Self {
            host,
            clock,
            worker,
            driver,
            slot,
        }
    }

    fn revision(&self) -> u64 {
        self.host.kernel().config_version(self.worker).unwrap()
    }

    // Only this disposable Host is edited. Use the revision the trial owns,
    // never advance past another editor's accepted or parked replacement.
    fn select(&mut self, expected: u64, route: Route) -> Result<u64, ReplaceError> {
        assert!(self.host.rounds().is_empty() && !self.host.programs_busy());
        let mut next = self
            .host
            .kernel()
            .config(self.worker)
            .unwrap()
            .as_ref()
            .clone();
        let target = next.target.program.as_mut().unwrap();
        target.id = route.id;
        target.version = Some(route.pin);
        let version = ConfigVersion::new(expected.checked_add(1).unwrap()).unwrap();
        self.host.kernel_mut().replace_config(
            self.worker,
            Arc::new(next),
            version,
            self.clock.now_us(),
        )?;
        assert_eq!(self.revision(), version.get());
        Ok(version.get())
    }

    fn classify(&mut self, route: Route, reading: Reading) -> bool {
        let cursor = self.host.bus().stats().latest_seq;
        {
            let mut slot = self.slot.lock().unwrap();
            assert!(slot.input.replace((self.worker, reading)).is_none());
            assert!(slot.answer.is_none());
        }
        let event = Event::ExternalChannel {
            channel: "measure".into(),
        };
        assert_eq!(self.host.deliver(event, self.clock.now_us()), 1);
        assert!(perf::drive_until(&mut self.host, &self.clock, LIMIT, |h| {
            h.rounds().is_empty() && !h.programs_busy()
        }));
        // Require one dispatch and completion on each side. The reply alone
        // cannot establish which program the Host actually dispatched.
        let events = self.host.bus().snapshot(cursor);
        for (source, program) in [(self.driver, DRIVER), (self.worker, route.id)] {
            let of_kind = |kind| {
                events
                    .iter()
                    .filter(|e| e.trigger == Some(source) && e.kind == kind)
                    .collect::<Vec<_>>()
            };
            let started = of_kind(EventKind::ProgramStarted);
            let finished = of_kind(EventKind::ProgramFinished);
            assert_eq!(
                (started.len(), finished.len()),
                (1, 1),
                "{source:?} {events:?}"
            );
            assert_eq!(started[0].data["program"], program);
            assert!(started[0].round.is_some());
            assert_eq!(started[0].round, finished[0].round);
            assert_eq!(finished[0].data["status"], "finished", "{events:?}");
        }
        let (actual, alert) = self
            .slot
            .lock()
            .unwrap()
            .answer
            .take()
            .expect("paired reply");
        assert_eq!(actual, route);
        alert
    }

    fn score(&mut self, route: Route, cases: &[Case; 4]) -> Score {
        let mut score = Score::default();
        for &(reading, expected) in cases {
            let alert = self.classify(route, reading);
            score.correct += u8::from(alert == expected);
            score.false_alarms += u8::from(alert && !expected);
        }
        score
    }
}

#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
struct Score {
    correct: u8,
    false_alarms: u8,
}

fn improves(old: [Score; 2], new: [Score; 2]) -> bool {
    new[0].correct > old[0].correct
        && new[1].correct >= old[1].correct
        && new[1].false_alarms <= old[1].false_alarms
}

fn evaluate() {
    let mut trial = Trial::new();
    let mut active = ORIGINAL;
    let mut revision = trial.revision();
    for (proposal, held_out) in TRIALS {
        let baseline = [
            trial.score(active, &CALIBRATION),
            trial.score(active, &held_out),
        ];
        let candidate_version = trial.select(revision, proposal).unwrap();
        let candidate = [
            trial.score(proposal, &CALIBRATION),
            trial.score(proposal, &held_out),
        ];
        let keep = improves(baseline, candidate);
        if keep {
            active = proposal;
            revision = candidate_version;
        } else {
            revision = trial.select(candidate_version, active).unwrap();
        }
        // A separate subsequent invocation must use the adopted or restored
        // route on the original handle, independent of the candidate's reply.
        let confirmed = trial.classify(active, (6, 2));
        assert_eq!(confirmed, keep);
        println!(
            "{}",
            json!({
                "proposal": {"id": proposal.id, "pin": proposal.pin, "config": candidate_version},
                "cases_per_split": CALIBRATION.len(),
                "calibration": {"old": baseline[0], "new": candidate[0]},
                "held_out": {"old": baseline[1], "new": candidate[1]},
                "keep": keep, "confirmation_alert": confirmed,
                "active": {"id": active.id, "pin": active.pin, "config": revision},
            })
        );
        assert_eq!(keep, proposal == CONTRAST);
    }
    assert_eq!((active, revision), (CONTRAST, 4));
}

fn main() {
    evaluate();
}

#[test]
fn rollback_and_adoption_are_confirmed_by_later_calls() {
    evaluate();
}

#[test]
fn stale_rollback_does_not_overwrite_a_newer_edit() {
    let mut trial = Trial::new();
    let proposal = trial.select(trial.revision(), SENSITIVE).unwrap();
    let newer = trial.select(proposal, CONTRAST).unwrap();
    assert!(matches!(
        trial.select(proposal, ORIGINAL),
        Err(ReplaceError::Version { .. })
    ));
    assert_eq!(trial.revision(), newer);
    assert!(trial.classify(CONTRAST, (6, 1)));
}

#[test]
fn unavailable_pin_leaves_the_existing_route_callable() {
    use hyperreactor_kernel::triggers::TargetError;
    let mut trial = Trial::new();
    let original = trial.revision();
    let missing = Route {
        pin: SENSITIVE.pin + 1,
        ..SENSITIVE
    };
    assert!(matches!(
        trial.select(original, missing),
        Err(ReplaceError::Target(TargetError::ProgramVersion { program, expected, actual }))
            if program == missing.id && expected == missing.pin && actual == SENSITIVE.pin
    ));
    assert_eq!(trial.revision(), original);
    assert!(!trial.classify(ORIGINAL, (6, 2)));
}

#[test]
fn equal_validation_accuracy_with_more_false_alarms_is_a_regression() {
    let score = |correct, false_alarms| Score {
        correct,
        false_alarms,
    };
    assert!(!improves(
        [score(3, 0), score(3, 0)],
        [score(4, 0), score(3, 1)],
    ));
}
