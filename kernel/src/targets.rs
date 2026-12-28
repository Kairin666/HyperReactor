//! Host-published, ranked candidates. One ledger per logical task, shared by
//! every authorized trigger. No model-provided coordinates or identity keys.
//!
//! Two kinds of set share this module. A published set ([`TargetSet::new`])
//! serves the snapshot the host published last. A dynamic set
//! ([`TargetSet::with_source`]) asks a [`CandidateSource`] for the current
//! members when the pointer is reserved, deduplicates by a caller-supplied
//! [`TaskKey`] and consumes a member only after the host confirms success.
use crate::{Handle, Kernel, Turn, roi::Roi, tools::Stream, tracking::Identity};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, TryLockError, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

/// Ledger capacity. The oldest consumed identity is recycled at the limit, so a
/// long-lived set never stops serving any-click.
const TAKEN_LIMIT: usize = 65536;
/// Most members one observation may carry.
const MEMBER_LIMIT: usize = 256;
/// Bounded queue of quarantine transitions waiting for the host observer.
/// Host drains after every lifecycle operation; the cap protects direct library
/// users that never install an observer from unbounded memory growth.
const QUARANTINE_NOTICE_LIMIT: usize = 65_536;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Candidate {
    pub id: Identity,
    pub bounds: Roi,
}
impl Candidate {
    pub fn center(self) -> (i32, i32) {
        let (w, h) = self.bounds.dimensions();
        self.bounds.desktop(w / 2, h / 2).unwrap()
    }
}

#[derive(Default)]
struct State {
    version: u64,
    captured: u64,
    items: Vec<Candidate>,
    // Entries cover both pending effects and consumed identities.
    taken: HashSet<Identity>,
    // Identities held by an outstanding lease. Never recycled while in flight.
    leased: HashSet<Identity>,
    // Reservation order, oldest first.
    order: VecDeque<Identity>,
}
impl State {
    /// Free the oldest consumed identity. An identity with an outstanding lease is
    /// never recycled, so an in-flight effect is never reserved twice.
    fn recycle(&mut self) -> bool {
        let mut i = 0;
        while i < self.order.len() {
            let id = self.order[i];
            if !self.taken.contains(&id) {
                self.order.remove(i);
            } else if self.leased.contains(&id) {
                i += 1;
            } else {
                self.order.remove(i);
                self.taken.remove(&id);
                return true;
            }
        }
        false
    }
    /// Drop log entries whose identity was released again.
    fn compact(&mut self) {
        let Self { order, taken, .. } = self;
        order.retain(|id| taken.contains(id));
    }
}

/// One member of a dynamic set, as the source reports it right now.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Member {
    /// Trusted identity: instance namespace, object number, object generation.
    pub id: Identity,
    pub bounds: Roi,
    /// Present but not actionable. It keeps its identity continuity.
    pub visible: bool,
}

/// The scene the members belong to. A change of either part resets the set.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct Scene {
    /// Page or application instance. Every member identity carries the same one.
    pub namespace: u64,
    /// Scene generation inside the instance: navigation, level restart, reload.
    pub epoch: u64,
}

/// Current members of a dynamic set, in preference order.
#[derive(Clone, Debug)]
pub struct Observation {
    pub scene: Scene,
    /// Host revision of this observation. It never rewinds over the life of the
    /// set, across scenes included, and a repeated version must repeat the same
    /// observation.
    pub version: u64,
    /// Host monotonic time of the observation. It never goes backwards.
    pub captured_us: u64,
    pub members: Vec<Member>,
}

/// Latest observation provider, evaluated when the pointer is reserved.
/// `observe` runs under the set lock: keep it short, never block, never
/// capture or run inference, and never call back into the set.
pub trait CandidateSource: Send + Sync {
    /// `None` means no usable observation; the last snapshot is kept.
    fn observe(&self, now: u64) -> Option<Observation>;
}
impl<F> CandidateSource for F
where
    F: Fn(u64) -> Option<Observation> + Send + Sync,
{
    fn observe(&self, now: u64) -> Option<Observation> {
        (self)(now)
    }
}

/// Bounds of one dynamic ledger. Every limit must be greater than zero.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LedgerLimits {
    /// A reservation not settled within this time is released, or quarantined
    /// when its effect may already have happened.
    pub lease_ttl_us: u64,
    /// A task key idle for this long drops its consumed identities, once it has
    /// nothing in flight and nothing quarantined.
    pub task_ttl_us: u64,
    /// Consumed identities per task key. The oldest is forgotten first.
    pub consumed_limit: usize,
    /// Identities per task key that may wait for a host decision. In-flight
    /// reservations count toward it, and reservations fail closed while it is full.
    pub quarantine_limit: usize,
    /// Task keys retained by one set. The least recently active idle key is
    /// evicted first, then the earliest entry, then the smallest key. Keys with
    /// quarantined or in-flight members are never evicted.
    pub task_limit: usize,
}
impl LedgerLimits {
    pub fn new(lease_ttl_us: u64, task_ttl_us: u64) -> Self {
        Self {
            lease_ttl_us,
            task_ttl_us,
            consumed_limit: 4096,
            quarantine_limit: 64,
            task_limit: 64,
        }
    }
    fn valid(&self) -> bool {
        self.lease_ttl_us > 0
            && self.task_ttl_us > 0
            && self.consumed_limit > 0
            && self.quarantine_limit > 0
            && self.task_limit > 0
    }
}

/// Logical task key. Every trigger and round that presents the same key in the
/// same scope, set and scene shares one ledger.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct TaskKey {
    pub scope: u64,
    pub id: u64,
}

/// Host decision on a started effect. Nothing is consumed or released without it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Receipt {
    /// The host confirmed the effect. It consumes only if the device also
    /// reported success; otherwise the member is quarantined.
    Success,
    /// The effect did not happen.
    Failure,
    /// The outcome is unknown.
    Uncertain,
}

/// Host decision on a quarantined member.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Resolution {
    /// The effect did happen: the member is consumed.
    Consumed,
    /// The effect did not happen: the member is free again.
    Released,
}

/// What a receipt or a quarantine resolution did.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Disposition {
    Consumed,
    Released,
    Quarantined,
    /// The reservation belonged to a previous scene. Nothing was recorded.
    Stale,
    /// No reservation or quarantined member matched.
    Unknown,
}

/// Why a member waits for a host decision.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QuarantineReason {
    /// The host reported an uncertain outcome.
    Uncertain,
    /// The host confirmed success, but the device never reported success.
    SuccessWithoutDeviceSuccess,
    /// The device accepted the start and never reported.
    NoDeviceReport,
    /// The device reported success and the host never decided.
    Unconfirmed,
}

/// One quarantined member of a task key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QuarantinedMember {
    pub id: Identity,
    /// Host time at which the member entered quarantine.
    pub since_us: u64,
    pub reason: QuarantineReason,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReservationState {
    /// Held for the device. No effect has started.
    Reserved,
    /// The device accepted the start. No device report yet.
    Started,
    /// The device reported. The host has not decided yet.
    Reported,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReservationInfo {
    pub task: TaskKey,
    pub member: Identity,
    pub scene: Scene,
    pub state: ReservationState,
    pub device_reported: Option<bool>,
    pub expires_us: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LedgerStats {
    pub consumed: usize,
    pub quarantined: usize,
    /// Reservations in flight for this key in the current scene.
    pub held: usize,
    pub last_active_us: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Snapshot {
    pub scene: Scene,
    pub version: u64,
    pub captured_us: u64,
    pub members: Vec<Member>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Swept {
    /// Reservations freed because no effect can have happened.
    pub released: usize,
    /// Reservations of the current scene quarantined because the effect may have happened.
    pub quarantined: usize,
    /// Reservations of a previous scene dropped by timeout.
    pub stale: usize,
    /// Task keys whose consumed identities were dropped by the idle TTL.
    pub tasks: usize,
}

/// What an atomic host-side release of an idle task key did.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum IdleRelease {
    /// The key was released; these consumed/quarantined entries were dropped.
    Released {
        consumed: usize,
        quarantined: usize,
    },
    /// A reservation for the key is still live. Nothing was changed.
    InFlight,
    /// There is no active set or the key holds nothing to release.
    Empty,
}

struct Reservation {
    task: TaskKey,
    member: Identity,
    scene: Scene,
    state: ReservationState,
    device: Option<bool>,
    expires: u64,
}

#[derive(Default)]
struct TaskLedger {
    consumed: HashSet<Identity>,
    // The same identities as `consumed`, oldest first.
    order: VecDeque<Identity>,
    quarantined: HashMap<Identity, QuarantinedMember>,
    created: u64,
    last_active: u64,
}
impl TaskLedger {
    /// An identity that reappeared after a gap is a different member.
    fn forget(&mut self, id: &Identity) {
        if self.consumed.remove(id) {
            self.order.retain(|c| c != id);
        }
    }
    fn consume(&mut self, id: Identity, limit: usize) {
        if self.consumed.contains(&id) {
            return;
        }
        if self.consumed.len() >= limit
            && let Some(oldest) = self.order.pop_front()
        {
            self.consumed.remove(&oldest);
        }
        self.consumed.insert(id);
        self.order.push_back(id);
    }
    fn clear(&mut self) {
        self.consumed.clear();
        self.order.clear();
        self.quarantined.clear();
    }
}

struct DynamicState {
    source: Arc<dyn CandidateSource>,
    limits: LedgerLimits,
    region: Roi,
    // Current snapshot age limit. Kept beside the region so a host that
    // changes viewport/age reconfigures both under the same ledger lock.
    age: u64,
    scene: Option<Scene>,
    version: u64,
    captured: u64,
    // Members of the last accepted observation.
    snapshot: Vec<Member>,
    tasks: HashMap<TaskKey, TaskLedger>,
    reservations: Vec<(Stream, Reservation)>,
    // Incremental quarantine transitions since the host last drained them.
    // Every expiry/receipt/operator operation runs under this same lock, so the
    // host never needs a before/after scan of all quarantined members.
    quarantine_notices: VecDeque<(TaskKey, QuarantinedMember)>,
    // Latest host time any operation saw. Stands in for operations without one.
    clock: u64,
}
impl DynamicState {
    fn guard(shared: &Mutex<Self>) -> MutexGuard<'_, Self> {
        shared.lock().unwrap_or_else(PoisonError::into_inner)
    }
    /// The device path never waits for another kernel's ledger.
    fn try_guard(shared: &Mutex<Self>) -> Option<MutexGuard<'_, Self>> {
        match shared.try_lock() {
            Ok(guard) => Some(guard),
            Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    fn held(&self, task: TaskKey) -> usize {
        let scene = self.scene;
        self.reservations
            .iter()
            .filter(|(_, r)| r.task == task && Some(r.scene) == scene)
            .count()
    }
    fn blocked(&self, task: TaskKey, id: Identity) -> bool {
        let scene = self.scene;
        self.tasks
            .get(&task)
            .is_some_and(|l| l.consumed.contains(&id) || l.quarantined.contains_key(&id))
            || self
                .reservations
                .iter()
                .any(|(_, r)| r.task == task && Some(r.scene) == scene && r.member == id)
    }
    fn sound(&self, obs: &Observation) -> bool {
        let mut keys = HashSet::new();
        obs.members.len() <= MEMBER_LIMIT
            && obs.members.iter().all(|m| {
                m.id.namespace == obs.scene.namespace
                    && self.region.contains(m.bounds)
                    && keys.insert(m.id)
            })
    }

    /// Re-evaluate the source. `None` keeps the last snapshot and serves nothing.
    fn observe(&mut self, now: u64) -> Option<()> {
        let obs = self.source.observe(now)?;
        // Versions and capture times never rewind. A version that repeats must
        // repeat the same observation.
        if obs.version == 0
            || obs.version < self.version
            || obs.captured_us < self.captured
            || !self.sound(&obs)
        {
            return None;
        }
        if obs.version == self.version {
            let unchanged = Some(obs.scene) == self.scene
                && obs.captured_us == self.captured
                && obs.members == self.snapshot;
            return unchanged.then_some(());
        }
        if self.scene != Some(obs.scene) {
            // Nothing crosses a scene: no snapshot, no consumed, no quarantine.
            // Reservations of the old scene stay until a receipt or their timeout
            // and block nothing in the new one. The accepted switch also voids
            // pending notifications from the old task ledgers just cleared here:
            // `refresh` may have queued an old-scene timeout earlier in this same
            // call, and broadcasting it after the clear would name a quarantine
            // that no read can find.
            self.scene = Some(obs.scene);
            self.snapshot.clear();
            self.tasks.clear();
            self.quarantine_notices.clear();
        }
        // An object number that comes back after a gap without a new generation
        // is a different member: it inherits no consumed state. Quarantined and
        // in-flight identities keep blocking until the host decides.
        let previous: HashSet<Identity> = self.snapshot.iter().map(|m| m.id).collect();
        let appeared: Vec<Identity> = obs
            .members
            .iter()
            .map(|m| m.id)
            .filter(|id| !previous.contains(id))
            .collect();
        for ledger in self.tasks.values_mut() {
            for id in &appeared {
                ledger.forget(id);
            }
        }
        self.version = obs.version;
        self.captured = obs.captured_us;
        self.snapshot = obs.members;
        Some(())
    }

    /// Drop task keys that hold nothing and have nothing in flight.
    fn reap(&mut self) {
        let scene = self.scene;
        let Self {
            tasks,
            reservations,
            ..
        } = self;
        tasks.retain(|task, ledger| {
            !ledger.consumed.is_empty()
                || !ledger.quarantined.is_empty()
                || reservations
                    .iter()
                    .any(|(_, r)| r.task == *task && Some(r.scene) == scene)
        });
    }

    fn evict(&mut self) -> bool {
        let scene = self.scene;
        let victim = self
            .tasks
            .iter()
            .filter(|(task, ledger)| {
                ledger.quarantined.is_empty()
                    && !self
                        .reservations
                        .iter()
                        .any(|(_, r)| r.task == **task && Some(r.scene) == scene)
            })
            // Least recently active first, then the earliest entry, then the key:
            // the victim never depends on hash order.
            .min_by_key(|(task, ledger)| (ledger.last_active, ledger.created, task.scope, task.id))
            .map(|(task, _)| *task);
        victim.is_some_and(|task| self.tasks.remove(&task).is_some())
    }

    fn touch(&mut self, task: TaskKey, now: u64) -> bool {
        if !self.tasks.contains_key(&task)
            && self.tasks.len() >= self.limits.task_limit
            && !self.evict()
        {
            return false;
        }
        self.clock = self.clock.max(now);
        let created = self.tasks.get(&task).map_or(now, |l| l.created);
        let ledger = self.tasks.entry(task).or_default();
        ledger.created = created;
        ledger.last_active = now;
        true
    }

    fn quarantine(
        &mut self,
        task: TaskKey,
        member: Identity,
        scene: Scene,
        reason: QuarantineReason,
        now: u64,
    ) {
        if Some(scene) != self.scene {
            return;
        }
        let entry = QuarantinedMember {
            id: member,
            since_us: now,
            reason,
        };
        let changed = {
            let ledger = self.tasks.entry(task).or_default();
            let previous = ledger.quarantined.insert(member, entry);
            previous != Some(entry)
        };
        if changed {
            if self.quarantine_notices.len() >= QUARANTINE_NOTICE_LIMIT {
                self.quarantine_notices.pop_front();
            }
            self.quarantine_notices.push_back((task, entry));
        }
    }

    fn consume(&mut self, task: TaskKey, member: Identity, scene: Scene, now: u64) {
        if Some(scene) != self.scene {
            return;
        }
        let limit = self.limits.consumed_limit;
        let ledger = self.tasks.entry(task).or_default();
        ledger.consume(member, limit);
        ledger.last_active = now;
    }

    /// Settle one reservation by the timeout rule. An effect that cannot have
    /// happened is released; one that may have happened is quarantined, never
    /// released and never retried.
    fn time_out(&mut self, r: Reservation, now: u64) -> Disposition {
        if Some(r.scene) != self.scene {
            return Disposition::Stale;
        }
        let reason = match (r.state, r.device) {
            (ReservationState::Reserved, _) | (ReservationState::Reported, Some(false)) => {
                return Disposition::Released;
            }
            (ReservationState::Started, _) => QuarantineReason::NoDeviceReport,
            (ReservationState::Reported, _) => QuarantineReason::Unconfirmed,
        };
        self.quarantine(r.task, r.member, r.scene, reason, now);
        Disposition::Quarantined
    }

    /// Apply a host receipt that arrived inside the lease.
    fn decide(&mut self, r: Reservation, receipt: Receipt, now: u64) -> Disposition {
        if Some(r.scene) != self.scene {
            return Disposition::Stale;
        }
        match receipt {
            // Consumption needs the device report and the host receipt together.
            Receipt::Success if r.device == Some(true) => {
                self.consume(r.task, r.member, r.scene, now);
                Disposition::Consumed
            }
            Receipt::Success => {
                self.quarantine(
                    r.task,
                    r.member,
                    r.scene,
                    QuarantineReason::SuccessWithoutDeviceSuccess,
                    now,
                );
                Disposition::Quarantined
            }
            Receipt::Failure => Disposition::Released,
            Receipt::Uncertain => {
                self.quarantine(r.task, r.member, r.scene, QuarantineReason::Uncertain, now);
                Disposition::Quarantined
            }
        }
    }

    /// Host-only atomic scene close. The dynamic identity is `(namespace,
    /// epoch)`; when the Host learns the epoch changed it must not keep judging
    /// old-scene reservations against the old `scene` while the candidate
    /// source is temporarily `None`. Clearing the active scene/snapshot/tasks
    /// makes every old reservation stale (at timeout or receipt), never a
    /// current-scene quarantine. Version/capture watermarks stay monotonic.
    fn seal_scene(&mut self, now: u64) -> Swept {
        self.clock = self.clock.max(now);
        self.scene = None;
        self.snapshot.clear();
        self.tasks.clear();
        // Notices still queued for the tasks just discarded are void too. A
        // Host that observed a real epoch switch must not later publish an old
        // quarantine that its own sealed ledger can no longer show.
        self.quarantine_notices.clear();
        self.expire(now)
    }

    /// Time out reservations and idle task keys.
    fn expire(&mut self, now: u64) -> Swept {
        self.clock = self.clock.max(now);
        let mut swept = Swept::default();
        let mut i = 0;
        while i < self.reservations.len() {
            if self.reservations[i].1.expires > now {
                i += 1;
                continue;
            }
            let (_, r) = self.reservations.remove(i);
            match self.time_out(r, now) {
                Disposition::Released => swept.released += 1,
                Disposition::Quarantined => swept.quarantined += 1,
                _ => swept.stale += 1,
            }
        }
        // An idle key keeps its consumed identities while anything is undecided.
        let ttl = self.limits.task_ttl_us;
        let scene = self.scene;
        let Self {
            tasks,
            reservations,
            ..
        } = self;
        for (task, ledger) in tasks.iter_mut() {
            if ledger.consumed.is_empty() || now.saturating_sub(ledger.last_active) <= ttl {
                continue;
            }
            let undecided = !ledger.quarantined.is_empty()
                || reservations
                    .iter()
                    .any(|(_, r)| r.task == *task && Some(r.scene) == scene);
            if !undecided {
                ledger.consumed.clear();
                ledger.order.clear();
                swept.tasks += 1;
            }
        }
        self.reap();
        swept
    }

    /// A lease disappeared without a device report.
    fn abandon(&mut self, stream: Stream) {
        let Some(i) = self.reservations.iter().position(|(s, _)| *s == stream) else {
            return;
        };
        let (_, r) = self.reservations.remove(i);
        let now = self.clock;
        self.time_out(r, now);
    }

    fn report(&mut self, stream: Stream, success: bool) {
        if let Some((_, r)) = self.reservations.iter_mut().find(|(s, _)| *s == stream) {
            r.state = ReservationState::Reported;
            r.device = Some(success);
        }
    }

    fn reserve(
        &mut self,
        task: TaskKey,
        stream: Stream,
        age: u64,
        now: u64,
        filter: Option<&MemberFilter>,
    ) -> Option<(Candidate, u64, u64, Scene)> {
        self.expire(now);
        self.observe(now)?;
        if now.checked_sub(self.captured)? > age {
            return None;
        }
        let scene = self.scene?;
        // Every in-flight reservation must still fit in the quarantine.
        let quarantined = self.tasks.get(&task).map_or(0, |l| l.quarantined.len());
        if quarantined + self.held(task) >= self.limits.quarantine_limit {
            return None;
        }
        let member = *self.snapshot.iter().find(|m| {
            m.visible
                && !self.blocked(task, m.id)
                && filter.is_none_or(|filter| {
                    filter(
                        Candidate {
                            id: m.id,
                            bounds: m.bounds,
                        },
                        self.version,
                    )
                })
        })?;
        if !self.touch(task, now) {
            return None;
        }
        self.reservations.push((
            stream,
            Reservation {
                task,
                member: member.id,
                scene,
                state: ReservationState::Reserved,
                device: None,
                expires: now.saturating_add(self.limits.lease_ttl_us),
            },
        ));
        Some((
            Candidate {
                id: member.id,
                bounds: member.bounds,
            },
            self.version,
            self.captured.saturating_add(age),
            scene,
        ))
    }

    /// The reserved member must still be visible where it was, in the same scene.
    fn current(&self, candidate: Candidate, scene: Scene) -> bool {
        self.scene == Some(scene)
            && self
                .snapshot
                .iter()
                .any(|m| m.id == candidate.id && m.visible && m.bounds == candidate.bounds)
    }

    fn settle(&mut self, stream: Stream, receipt: Receipt, now: u64) -> Disposition {
        let disposition = match self.reservations.iter().position(|(s, _)| *s == stream) {
            None => Disposition::Unknown,
            Some(i) => {
                // A receipt never revives a reservation whose lease already timed out.
                let expired = self.reservations[i].1.expires <= now;
                let (_, r) = self.reservations.remove(i);
                if expired {
                    self.time_out(r, now)
                } else {
                    self.decide(r, receipt, now)
                }
            }
        };
        self.expire(now);
        disposition
    }

    fn resolve(
        &mut self,
        task: TaskKey,
        member: Identity,
        resolution: Resolution,
        now: u64,
    ) -> (Disposition, Option<QuarantinedMember>) {
        // Expiry is always first. A lease that has reached its deadline is
        // quarantined (and queued for observation) before the operator removes
        // or reclassifies that entry, so the returned prior is complete and
        // release/resolve cannot swallow the timeout transition.
        self.expire(now);
        let Some(scene) = self.scene else {
            return (Disposition::Unknown, None);
        };
        let Some(previous) = self
            .tasks
            .get_mut(&task)
            .and_then(|l| l.quarantined.remove(&member))
        else {
            return (Disposition::Unknown, None);
        };
        let disposition = match resolution {
            Resolution::Consumed => {
                self.consume(task, member, scene, now);
                Disposition::Consumed
            }
            Resolution::Released => Disposition::Released,
        };
        // Removing the last undecided member can make an old consumed set idle
        // retroactively. Re-apply the same TTL/reap rules at this instant so
        // stats and next_deadline_us never leave an already-due ledger behind.
        self.expire(now);
        (disposition, Some(previous))
    }

    fn release(&mut self, task: TaskKey, now: u64) -> bool {
        self.expire(now);
        let Some(ledger) = self.tasks.get_mut(&task) else {
            return false;
        };
        let released = !ledger.consumed.is_empty() || !ledger.quarantined.is_empty();
        ledger.clear();
        self.reap();
        released
    }

    /// Release only when no live reservation for this key remains. Checking and
    /// dropping happen under the one ledger lock, so a late in-flight effect
    /// cannot race a key release and begin sharing that key with a new task.
    fn release_if_idle(&mut self, task: TaskKey, now: u64) -> IdleRelease {
        self.expire(now);
        if self.held(task) > 0 {
            return IdleRelease::InFlight;
        }
        let Some(ledger) = self.tasks.get(&task) else {
            return IdleRelease::Empty;
        };
        let consumed = ledger.consumed.len();
        let quarantined = ledger.quarantined.len();
        if consumed == 0 && quarantined == 0 {
            return IdleRelease::Empty;
        }
        self.release(task, now);
        IdleRelease::Released {
            consumed,
            quarantined,
        }
    }

    /// The host confirms the logical task succeeded. A key with an undecided
    /// member cannot be confirmed; release it explicitly instead.
    fn confirm(&mut self, task: TaskKey, now: u64) -> bool {
        self.expire(now);
        let undecided = self
            .tasks
            .get(&task)
            .is_some_and(|l| !l.quarantined.is_empty())
            || self.held(task) > 0;
        !undecided && self.release(task, now)
    }
}

pub struct TargetSet {
    region: Roi,
    age: u64,
    state: Arc<Mutex<State>>,
    dynamic: Option<Arc<DynamicShared>>,
}
/// The dynamic ledger and a counter that never needs the lock.
struct DynamicShared {
    state: Mutex<DynamicState>,
    /// Leases whose device report or drop could not be recorded because the
    /// ledger was busy. They stay unconfirmed and follow the timeout rule.
    unconfirmed: AtomicU64,
}
type MemberFilter = dyn Fn(Candidate, u64) -> bool + Send + Sync;

#[derive(Clone)]
pub struct AnyMatching {
    owner: Handle,
    age: u64,
    state: Weak<Mutex<State>>,
    dynamic: Option<DynamicBinding>,
    /// Optional per-grant restriction of the members this grant may reserve.
    /// It is evaluated against the observation version that supplies the
    /// member and again against the freshest observation before submit. It
    /// never creates or divides the task ledger.
    filter: Option<Arc<MemberFilter>>,
}
#[derive(Clone)]
struct DynamicBinding {
    ledger: Weak<DynamicShared>,
    task: Option<TaskKey>,
    stream: Option<Arc<Mutex<Option<Stream>>>>,
}
impl DynamicBinding {
    fn stream(&self) -> Option<Stream> {
        let cell = self.stream.as_ref()?;
        *cell.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl TargetSet {
    pub fn new(region: Roi, max_age_us: u64) -> Self {
        Self {
            region,
            age: max_age_us,
            state: Arc::default(),
            dynamic: None,
        }
    }
    /// Dynamic set. Members are re-evaluated from `source` at every reservation.
    pub fn with_source(
        region: Roi,
        max_age_us: u64,
        source: impl CandidateSource + 'static,
        limits: LedgerLimits,
    ) -> Option<Self> {
        limits.valid().then(|| Self {
            region,
            age: max_age_us,
            state: Arc::default(),
            dynamic: Some(Arc::new(DynamicShared {
                state: Mutex::new(DynamicState {
                    source: Arc::new(source),
                    limits,
                    region,
                    age: max_age_us,
                    scene: None,
                    version: 0,
                    captured: 0,
                    snapshot: Vec::new(),
                    tasks: HashMap::new(),
                    reservations: Vec::new(),
                    quarantine_notices: VecDeque::new(),
                    clock: 0,
                }),
                unconfirmed: AtomicU64::new(0),
            })),
        })
    }
    /// Host only. Apply a new region/age to this dynamic set without replacing
    /// the Arc: the accepted observation, task ledgers (consumed, quarantined,
    /// in-flight) and reservations stay exactly as they were. The next
    /// reservation observes the source under the new bounds and age; the next
    /// submit revalidates under the same current policy. An observation with a
    /// member outside the new region is unsound and is refused by `observe`.
    pub(crate) fn reconfigure(&self, region: Roi, max_age_us: u64) -> bool {
        let Some(dynamic) = &self.dynamic else {
            return false;
        };
        let mut d = DynamicState::guard(&dynamic.state);
        d.region = region;
        d.age = max_age_us;
        true
    }
    /// Host only. All users of the same set arbitrate against one ledger.
    pub fn grant(&self, owner: Handle) -> AnyMatching {
        self.granted(owner, None)
    }
    /// Host only. A grant restricted to the members `filter` accepts at the
    /// observation version that is current when the member is chosen. All
    /// grants made by the same set still arbitrate in the same per-task
    /// ledger; changing a selector never creates a second ledger. The filter
    /// is checked again before submit against the freshest observation.
    pub fn grant_where(
        &self,
        owner: Handle,
        filter: impl Fn(Candidate, u64) -> bool + Send + Sync + 'static,
    ) -> AnyMatching {
        self.granted(owner, Some(Arc::new(filter)))
    }
    fn granted(&self, owner: Handle, filter: Option<Arc<MemberFilter>>) -> AnyMatching {
        AnyMatching {
            owner,
            // Published sets keep the age captured at grant time. Dynamic
            // reservations read `DynamicState::age` under the ledger lock so
            // reconfiguration applies to their next selection and submit.
            age: self.age,
            state: Arc::downgrade(&self.state),
            dynamic: self.dynamic.as_ref().map(|d| DynamicBinding {
                ledger: Arc::downgrade(d),
                task: None,
                stream: None,
            }),
            filter,
        }
    }
    /// Publish a full replacement in preference order. Version starts at 1.
    /// A malformed new snapshot invalidates the old one.
    pub fn publish(&self, version: u64, captured_us: u64, items: Vec<Candidate>) -> bool {
        if self.dynamic.is_some() {
            return false;
        }
        let mut keys = HashSet::new();
        let valid = items.len() <= 256
            && items
                .iter()
                .all(|c| self.region.contains(c.bounds) && keys.insert(c.id));
        let mut s = self.state.lock().unwrap();
        if version <= s.version {
            return false;
        }
        s.version = version;
        if !valid || captured_us < s.captured {
            s.items.clear();
            return false;
        }
        s.captured = captured_us;
        s.items = items;
        true
    }

    fn ledger(&self) -> Option<MutexGuard<'_, DynamicState>> {
        self.dynamic.as_ref().map(|d| DynamicState::guard(&d.state))
    }
    /// Re-evaluate the source now, outside a reservation. Call it on every
    /// scene or DOM change so a gap in presence is never missed.
    pub fn refresh(&self, now: u64) -> bool {
        let Some(mut d) = self.ledger() else {
            return false;
        };
        d.expire(now);
        d.observe(now).is_some()
    }
    /// Last accepted observation.
    pub fn snapshot(&self) -> Option<Snapshot> {
        let d = self.ledger()?;
        Some(Snapshot {
            scene: d.scene?,
            version: d.version,
            captured_us: d.captured,
            members: d.snapshot.clone(),
        })
    }
    /// Host decision on a started effect. This is the only way a member is
    /// consumed, released or quarantined. A receipt for a reservation whose
    /// lease already timed out follows the timeout rule instead.
    pub fn receipt(&self, stream: Stream, receipt: Receipt, now: u64) -> Disposition {
        let Some(mut d) = self.ledger() else {
            return Disposition::Unknown;
        };
        d.settle(stream, receipt, now)
    }
    /// Host decision on a quarantined member.
    pub fn resolve_quarantine(
        &self,
        task: TaskKey,
        member: Identity,
        resolution: Resolution,
        now: u64,
    ) -> Disposition {
        let Some(mut d) = self.ledger() else {
            return Disposition::Unknown;
        };
        d.resolve(task, member, resolution, now).0
    }
    /// Host-only resolution that also returns the exact removed quarantine
    /// entry (reason and entry time included), even when this very call first
    /// observed the lease expiry. The corresponding notice is already queued.
    pub(crate) fn resolve_quarantine_host(
        &self,
        task: TaskKey,
        member: Identity,
        resolution: Resolution,
        now: u64,
    ) -> (Disposition, Option<QuarantinedMember>) {
        let Some(mut d) = self.ledger() else {
            return (Disposition::Unknown, None);
        };
        d.resolve(task, member, resolution, now)
    }
    /// Host-only: atomically close the active dynamic scene when the Host knows
    /// the epoch changed. Old in-flight reservations remain recorded and become
    /// stale on timeout/receipt; old snapshots/tasks do not survive the switch.
    pub(crate) fn seal_scene(&self, now: u64) -> Swept {
        self.ledger()
            .map_or_else(Swept::default, |mut d| d.seal_scene(now))
    }
    /// Drain only new quarantine transitions queued under the ledger lock.
    /// Cost is proportional to new entries, never to the resident quarantine.
    pub(crate) fn take_quarantine_notices(&self) -> Vec<(TaskKey, QuarantinedMember)> {
        let Some(mut d) = self.ledger() else {
            return Vec::new();
        };
        d.quarantine_notices.drain(..).collect()
    }
    #[cfg(test)]
    /// Unit-test fixture only: enter one new quarantine through the same
    /// task-limit gate and queue transition as a real receipt/timeout. It never
    /// bypasses task or per-task quarantine capacity.
    pub(crate) fn seed_quarantine_for_test(
        &self,
        task: TaskKey,
        member: Identity,
        scene: Scene,
        now: u64,
    ) -> bool {
        let Some(mut d) = self.ledger() else {
            return false;
        };
        if let Some(active) = d.scene {
            if active != scene {
                return false;
            }
        } else {
            d.scene = Some(scene);
        }
        let before = d.tasks.get(&task).map_or(0, |ledger| ledger.quarantined.len());
        if before >= d.limits.quarantine_limit || !d.touch(task, now) {
            return false;
        }
        d.quarantine(task, member, scene, QuarantineReason::Uncertain, now);
        d.tasks
            .get(&task)
            .is_some_and(|ledger| ledger.quarantined.len() == before + 1)
    }
    /// Explicit release of a task key: consumed and quarantined members are dropped.
    pub fn release_task(&self, task: TaskKey, now: u64) -> bool {
        self.ledger().is_some_and(|mut d| d.release(task, now))
    }
    /// Host-only atomic variant of `release_task`: refuses while this key still
    /// has a live reservation, so an effect that may yet land can never share a
    /// key with a newly released/reselected task. Timeouts are applied first
    /// under the same lock. Returns the counts the release actually dropped.
    pub(crate) fn release_task_if_idle(&self, task: TaskKey, now: u64) -> IdleRelease {
        self.ledger().map_or(IdleRelease::Empty, |mut d| d.release_if_idle(task, now))
    }
    /// The host confirms the logical task succeeded, which releases its key.
    /// Fails while the key has an in-flight or quarantined member, and when the
    /// key holds nothing to release.
    pub fn confirm_task(&self, task: TaskKey, now: u64) -> bool {
        self.ledger().is_some_and(|mut d| d.confirm(task, now))
    }
    /// Time out reservations and idle task keys.
    pub fn sweep(&self, now: u64) -> Swept {
        self.ledger()
            .map_or_else(Swept::default, |mut d| d.expire(now))
    }
    /// Earliest future host instant at which `sweep` changes this ledger: a live
    /// reservation lease expires, or an idle task key's consumed identities are
    /// reclaimed. A quarantined member never expires, so it contributes no wake.
    pub fn next_deadline_us(&self, now: u64) -> Option<u64> {
        let d = self.ledger()?;
        let mut next = None;
        let mut offer = |at: u64| {
            if at > now {
                next = Some(next.map_or(at, |current: u64| current.min(at)));
            }
        };
        for (_, reservation) in &d.reservations {
            offer(reservation.expires);
        }
        let ttl = d.limits.task_ttl_us;
        let scene = d.scene;
        for (task, ledger) in &d.tasks {
            if ledger.consumed.is_empty() {
                continue;
            }
            let undecided = !ledger.quarantined.is_empty()
                || d.reservations
                    .iter()
                    .any(|(_, r)| r.task == *task && Some(r.scene) == scene);
            if !undecided
                && let Some(due) = ledger
                    .last_active
                    .checked_add(ttl)
                    .and_then(|at| at.checked_add(1))
            {
                offer(due);
            }
        }
        next
    }
    /// All quarantined members with their task keys, sorted deterministically.
    /// Host-only observer input for lifecycle events; still read-only.
    pub(crate) fn quarantine_entries(&self) -> Vec<(TaskKey, QuarantinedMember)> {
        let Some(d) = self.ledger() else {
            return Vec::new();
        };
        let mut entries: Vec<(TaskKey, QuarantinedMember)> = d
            .tasks
            .iter()
            .flat_map(|(task, ledger)| {
                ledger
                    .quarantined
                    .values()
                    .copied()
                    .map(move |member| (*task, member))
            })
            .collect();
        entries.sort_by_key(|(task, member)| {
            (
                task.scope,
                task.id,
                member.since_us,
                member.id.namespace,
                member.id.object,
                member.id.generation,
            )
        });
        entries
    }
    pub fn ledger_stats(&self, task: TaskKey) -> LedgerStats {
        let Some(d) = self.ledger() else {
            return LedgerStats::default();
        };
        let Some(ledger) = d.tasks.get(&task) else {
            return LedgerStats::default();
        };
        LedgerStats {
            consumed: ledger.consumed.len(),
            quarantined: ledger.quarantined.len(),
            held: d.held(task),
            last_active_us: Some(ledger.last_active),
        }
    }
    pub fn reservation(&self, stream: Stream) -> Option<ReservationInfo> {
        let d = self.ledger()?;
        let (_, r) = d.reservations.iter().find(|(s, _)| *s == stream)?;
        Some(ReservationInfo {
            task: r.task,
            member: r.member,
            scene: r.scene,
            state: r.state,
            device_reported: r.device,
            expires_us: r.expires,
        })
    }
    /// Quarantined members of a task key, oldest first. Read-only: disposing of
    /// one is `resolve_quarantine`.
    pub fn quarantined(&self, task: TaskKey) -> Vec<QuarantinedMember> {
        let Some(d) = self.ledger() else {
            return Vec::new();
        };
        let mut members: Vec<QuarantinedMember> = d
            .tasks
            .get(&task)
            .map_or_else(Vec::new, |l| l.quarantined.values().copied().collect());
        members.sort_by_key(|m| (m.since_us, m.id.namespace, m.id.object, m.id.generation));
        members
    }
    /// Leases whose device report or drop could not be recorded because the
    /// ledger was busy. They stay unconfirmed and follow the timeout rule.
    pub fn unconfirmed_leases(&self) -> u64 {
        self.dynamic
            .as_ref()
            .map_or(0, |d| d.unconfirmed.load(Ordering::Relaxed))
    }
}

type Check = dyn Fn(Candidate, u64) -> bool + Send + Sync;
pub(crate) struct Request {
    grant: AnyMatching,
    check: Box<Check>,
}
impl AnyMatching {
    pub(crate) fn request(
        &self,
        owner: Handle,
        check: impl Fn(Candidate, u64) -> bool + Send + Sync + 'static,
    ) -> Option<Request> {
        if self.owner != owner {
            return None;
        }
        // A dynamic grant carries no task key until `program_any_click_dynamic`
        // scopes it to one.
        let live = match &self.dynamic {
            Some(binding) => binding.task.is_some() && binding.ledger.strong_count() > 0,
            None => self.state.strong_count() > 0,
        };
        live.then(|| Request {
            grant: self.clone(),
            check: Box::new(check),
        })
    }
    fn scoped(&self, task: TaskKey) -> Option<Self> {
        let binding = self.dynamic.as_ref()?;
        Some(Self {
            owner: self.owner,
            age: self.age,
            state: Weak::new(),
            dynamic: Some(DynamicBinding {
                ledger: binding.ledger.clone(),
                task: Some(task),
                stream: Some(Arc::new(Mutex::new(None))),
            }),
            filter: self.filter.clone(),
        })
    }
    fn bind(&self, stream: Stream) {
        if let Some(cell) = self.dynamic.as_ref().and_then(|b| b.stream.as_ref()) {
            *cell.lock().unwrap_or_else(PoisonError::into_inner) = Some(stream);
        }
    }
}

struct DynamicLease {
    ledger: Weak<DynamicShared>,
    stream: Stream,
    scene: Scene,
    reported: bool,
}

pub(crate) struct Lease {
    state: Weak<Mutex<State>>,
    dynamic: Option<DynamicLease>,
    pub candidate: Candidate,
    version: u64,
    until: u64,
    consumed: bool,
}
impl Request {
    pub(crate) fn reserve(&self, now: u64) -> Option<Lease> {
        let Some(binding) = &self.grant.dynamic else {
            return self.reserve_published(now);
        };
        let shared = binding.ledger.upgrade()?;
        let mut d = DynamicState::try_guard(&shared.state)?;
        let age = d.age;
        let (candidate, version, until, scene) = d.reserve(
            binding.task?,
            binding.stream()?,
            age,
            now,
            self.grant.filter.as_deref(),
        )?;
        Some(Lease {
            state: Weak::new(),
            dynamic: Some(DynamicLease {
                ledger: binding.ledger.clone(),
                stream: binding.stream()?,
                scene,
                reported: false,
            }),
            candidate,
            version,
            until,
            consumed: false,
        })
    }
    fn reserve_published(&self, now: u64) -> Option<Lease> {
        let shared = self.grant.state.upgrade()?;
        let mut s = shared.try_lock().ok()?;
        if now.checked_sub(s.captured)? > self.grant.age {
            return None;
        }
        let filter = self.grant.filter.as_deref();
        let candidate = *s
            .items
            .iter()
            .find(|c| !s.taken.contains(&c.id) && filter.is_none_or(|f| f(**c, s.version)))?;
        if s.taken.len() >= TAKEN_LIMIT && !s.recycle() {
            return None;
        }
        s.taken.insert(candidate.id);
        s.leased.insert(candidate.id);
        s.order.push_back(candidate.id);
        if s.order.len() > 2 * TAKEN_LIMIT {
            s.compact();
        }
        Some(Lease {
            state: self.grant.state.clone(),
            dynamic: None,
            candidate,
            version: s.version,
            until: s.captured.saturating_add(self.grant.age),
            consumed: false,
        })
    }
    pub(crate) fn submit(
        &self,
        lease: &Lease,
        now: u64,
        start: impl FnOnce(u64) -> bool,
    ) -> Option<bool> {
        if now > lease.until {
            return None;
        }
        if !(self.check)(lease.candidate, lease.version) {
            return None;
        }
        let Some(dynamic) = &lease.dynamic else {
            return self.submit_published(lease, start);
        };
        let shared = dynamic.ledger.upgrade()?;
        let mut d = DynamicState::try_guard(&shared.state)?;
        // Final validation against the freshest observation, serialized with the
        // nonblocking device start.
        d.observe(now)?;
        if !d.current(lease.candidate, dynamic.scene) {
            return None;
        }
        // The selector that admitted the member is checked again against the
        // freshest observation. Metadata and membership come from that same
        // version; a refreshed label cannot keep an old match alive.
        if self
            .grant
            .filter
            .as_deref()
            .is_some_and(|filter| !filter(lease.candidate, d.version))
        {
            return None;
        }
        let until = d.captured.saturating_add(d.age);
        let reservation = d
            .reservations
            .iter_mut()
            .find(|(s, _)| *s == dynamic.stream)
            // A lease that timed out before the device start is never started.
            .filter(|(_, r)| r.state == ReservationState::Reserved && now < r.expires)?;
        let accepted = start(until);
        if accepted {
            reservation.1.state = ReservationState::Started;
        }
        Some(accepted)
    }
    fn submit_published(&self, lease: &Lease, start: impl FnOnce(u64) -> bool) -> Option<bool> {
        let shared = lease.state.upgrade()?;
        let s = shared.try_lock().ok()?;
        if s.version != lease.version {
            return None;
        }
        if self
            .grant
            .filter
            .as_deref()
            .is_some_and(|filter| !filter(lease.candidate, s.version))
        {
            return None;
        }
        // Serialize final validation and the nonblocking device start.
        Some(start(lease.until))
    }
}
impl Lease {
    pub(crate) fn finish(mut self, success: bool) {
        self.consumed = success;
        if let Some(dynamic) = &mut self.dynamic {
            // The device reported. Nothing is consumed or released here: the
            // host decides with `TargetSet::receipt`. This path never waits for
            // the ledger: a busy ledger leaves the reservation unconfirmed.
            dynamic.reported = true;
            if let Some(shared) = dynamic.ledger.upgrade() {
                match DynamicState::try_guard(&shared.state) {
                    Some(mut d) => d.report(dynamic.stream, success),
                    None => {
                        shared.unconfirmed.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(shared) = self.state.upgrade() {
            let mut s = shared.lock().unwrap();
            s.leased.remove(&self.candidate.id);
            if !self.consumed {
                s.taken.remove(&self.candidate.id);
            }
        }
        if let Some(dynamic) = &self.dynamic
            && !dynamic.reported
            && let Some(shared) = dynamic.ledger.upgrade()
        {
            // Never started: released. Started without a device report: the
            // effect may have happened, so the member is quarantined. A busy
            // ledger is not waited for: the reservation follows the timeout rule.
            match DynamicState::try_guard(&shared.state) {
                Some(mut d) => d.abandon(dynamic.stream),
                None => {
                    shared.unconfirmed.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
}

impl Kernel {
    /// Dynamic any-click. Preconditions, late binding and final validation are
    /// the ones of [`Kernel::program_any_click`]. The member is re-evaluated
    /// from the source when the pointer is reserved, deduplicated by `task`
    /// with every other trigger and round, and consumed only by
    /// [`TargetSet::receipt`].
    pub fn program_any_click_dynamic(
        &mut self,
        turn: Turn,
        grant: &AnyMatching,
        task: TaskKey,
        now: u64,
        check: impl Fn(Candidate, u64) -> bool + Send + Sync + 'static,
    ) -> Result<Stream, Turn> {
        self.program_any_click_dynamic_leased(turn, grant, task, now, Vec::new(), check)
    }

    /// Dynamic any-click with explicit extra resource classes from the selector
    /// effect. The same ledger, preconditions and late binding apply; the
    /// classes ride the final local click to the resource scheduler.
    pub fn program_any_click_dynamic_leased(
        &mut self,
        turn: Turn,
        grant: &AnyMatching,
        task: TaskKey,
        now: u64,
        extra_resources: Vec<crate::host::intent::Resource>,
        check: impl Fn(Candidate, u64) -> bool + Send + Sync + 'static,
    ) -> Result<Stream, Turn> {
        let Some(scoped) = grant.scoped(task) else {
            return Err(turn);
        };
        let stream = self.program_any_click_leased(turn, &scoped, now, extra_resources, check)?;
        scoped.bind(stream);
        Ok(stream)
    }
}

#[cfg(test)]
mod lifecycle_notice_tests {
    use super::*;

    fn identity(object: u64) -> Identity {
        Identity {
            namespace: 1,
            object,
            generation: 1,
        }
    }

    fn empty_dynamic_set(limits: LedgerLimits) -> TargetSet {
        TargetSet::with_source(
            Roi::new(0, 0, 10, 10).unwrap(),
            1_000_000,
            |_: u64| -> Option<Observation> { None },
            limits,
        )
        .expect("positive limits create a dynamic set")
    }

    /// Queue behaviour at the real default capacity: 64 task keys × 64
    /// quarantined members = 4096 resident entries. Every transition is queued
    /// individually; the last allowed slot and one replacement after an
    /// operator removal each yield exactly one notice. No 65th task or 65th
    /// member per task is constructed (the private `quarantine` helper is not
    /// allowed to bypass the production task/quarantine capacity model).
    #[test]
    fn quarantine_notices_stay_incremental_at_default_4096_capacity() {
        let limits = LedgerLimits::new(2_000_000, 60_000_000);
        let set = empty_dynamic_set(limits);
        let scene = Scene {
            namespace: 1,
            epoch: 1,
        };
        let per_task = limits.quarantine_limit;
        let total = limits.task_limit * per_task;
        {
            let mut d = set.ledger().expect("dynamic ledger");
            d.scene = Some(scene);
            // Fill the first 4095 legal task/member slots. The final task holds
            // 63 entries so the next single transition can reach full Q legally.
            for task_index in 0..limits.task_limit {
                let task = TaskKey {
                    scope: 11,
                    id: task_index as u64,
                };
                let entries = if task_index + 1 == limits.task_limit {
                    per_task - 1
                } else {
                    per_task
                };
                for member_index in 0..entries {
                    d.quarantine(
                        task,
                        identity(member_index as u64 + 1),
                        scene,
                        QuarantineReason::Uncertain,
                        1_000 + (task_index * per_task + member_index) as u64,
                    );
                }
            }
            assert_eq!(d.tasks.len(), limits.task_limit);
            assert_eq!(
                d.tasks.values().map(|ledger| ledger.quarantined.len()).sum::<usize>(),
                total - 1,
                "Q is one below full production capacity",
            );
        }

        // Each initial transition is queued once, in deterministic fill order.
        let notices = set.take_quarantine_notices();
        assert_eq!(notices.len(), total - 1);
        assert_eq!(
            notices.first(),
            Some(&(
                TaskKey { scope: 11, id: 0 },
                QuarantinedMember {
                    id: identity(1),
                    since_us: 1_000,
                    reason: QuarantineReason::Uncertain,
                }
            ))
        );
        assert!(set.take_quarantine_notices().is_empty(), "draining consumed the queue");

        // The one remaining slot on an already-retained task is a production-
        // reachable new transition. It alone yields exactly one notice; the
        // resident 4095 entries are neither copied nor re-announced.
        let last_task = TaskKey {
            scope: 11,
            id: (limits.task_limit - 1) as u64,
        };
        let last_member = identity(per_task as u64);
        {
            let mut d = set.ledger().expect("dynamic ledger");
            assert_eq!(
                d.tasks.get(&last_task).map(|ledger| ledger.quarantined.len()),
                Some(per_task - 1),
            );
            assert!(d.touch(last_task, 60_000), "existing task remains within task_limit");
            d.quarantine(
                last_task,
                last_member,
                scene,
                QuarantineReason::NoDeviceReport,
                60_000,
            );
            assert_eq!(d.tasks.len(), limits.task_limit);
            assert_eq!(
                d.tasks.values().map(|ledger| ledger.quarantined.len()).sum::<usize>(),
                total,
                "Q reaches exactly 4096 inside production limits",
            );
            assert_eq!(
                d.tasks.get(&last_task).map(|ledger| ledger.quarantined.len()),
                Some(per_task),
            );
        }
        let last = set.take_quarantine_notices();
        assert_eq!(last.len(), 1);
        assert_eq!(last[0].0, last_task);
        assert_eq!(last[0].1.id, last_member);
        assert_eq!(last[0].1.reason, QuarantineReason::NoDeviceReport);
        assert_eq!(last[0].1.since_us, 60_000);
        assert!(set.take_quarantine_notices().is_empty());
        assert_eq!(set.quarantine_entries().len(), total);

        // Repeated sweeps at full Q do no reporting work and keep every entry.
        for at in [70_000u64, 100_000, 500_000] {
            assert_eq!(set.sweep(at), Swept::default());
            assert!(set.take_quarantine_notices().is_empty());
        }
        assert_eq!(set.quarantine_entries().len(), total);

        // An operator removal followed by one new uncertain outcome in the
        // existing task refills the slot (Q remains 4096, tasks remains 64).
        // Only that one transition is announced.
        let first_task = TaskKey { scope: 11, id: 0 };
        let replacement = identity(9_999);
        {
            let mut d = set.ledger().expect("dynamic ledger");
            assert!(d
                .tasks
                .get_mut(&first_task)
                .and_then(|ledger| ledger.quarantined.remove(&identity(1)))
                .is_some());
            assert!(d.touch(first_task, 61_000));
            d.quarantine(
                first_task,
                replacement,
                scene,
                QuarantineReason::Uncertain,
                61_000,
            );
            assert_eq!(d.tasks.len(), limits.task_limit);
            assert_eq!(
                d.tasks.values().map(|ledger| ledger.quarantined.len()).sum::<usize>(),
                total,
            );
            assert_eq!(
                d.tasks.get(&first_task).map(|ledger| ledger.quarantined.len()),
                Some(per_task),
            );
        }
        let replacement_notice = set.take_quarantine_notices();
        assert_eq!(replacement_notice.len(), 1);
        assert_eq!(replacement_notice[0].0, first_task);
        assert_eq!(replacement_notice[0].1.id, replacement);
        assert_eq!(replacement_notice[0].1.since_us, 61_000);
        assert!(set.take_quarantine_notices().is_empty());
        assert_eq!(set.quarantine_entries().len(), total);
    }

    /// A seal clears the old task ledgers; any notices still queued for them
    /// become void under the same lock and cannot be broadcast later.
    #[test]
    fn seal_scene_discards_queued_notices_of_the_cleared_tasks() {
        let set = empty_dynamic_set(LedgerLimits::new(2_000_000, 60_000_000));
        let scene = Scene {
            namespace: 1,
            epoch: 1,
        };
        let task = TaskKey { scope: 13, id: 1 };
        {
            let mut d = set.ledger().expect("dynamic ledger");
            d.scene = Some(scene);
            d.quarantine(
                task,
                identity(7),
                scene,
                QuarantineReason::Uncertain,
                100,
            );
            assert_eq!(d.quarantine_notices.len(), 1);
            assert_eq!(d.seal_scene(101), Swept::default());
            assert!(d.scene.is_none());
            assert!(d.tasks.is_empty());
            assert!(d.quarantine_notices.is_empty(), "sealed old-task notices are void");
        }
        assert!(set.take_quarantine_notices().is_empty());
        assert!(set.quarantine_entries().is_empty());
    }
}
