//! Host-owned lifecycle and explicit operator disposition for AnyMatching tasks.
//!
//! The dynamic target ledger lives in one `TargetSet` owned by `ToolState`. This
//! module is the only production driver of its non-reservation lifecycle:
//! every host pass refreshes accepted observations and sweeps expired leases,
//! candidate publication refreshes immediately, and task confirmation/release
//! and quarantine resolution require a host-local operator capability.
//! The host never auto-confirms a successful click: consumed members keep
//! blocking the logical task until its owner explicitly confirms or releases it.

use super::Host;
use crate::obs::EventKind;
use crate::targets::{
    Disposition, IdleRelease, LedgerStats, QuarantineReason, QuarantinedMember, Resolution, TaskKey,
};
use serde_json::{Value, json};
use std::sync::Arc;

/// A host-local operator capability for AnyMatching task disposition.
///
/// It can only be minted by [`Host::authorize_any_task_operator`] and is
/// accepted only by that same `Host`. A clone keeps the capability; revoking
/// or dropping the host invalidates every copy. It is trusted embedding state,
/// not model-visible input and not part of checkpoint recovery.
#[derive(Clone)]
pub struct AnyTaskOperator {
    grant: Arc<AnyOperatorGrant>,
}

struct AnyOperatorGrant {
    actor: String,
}

impl AnyTaskOperator {
    /// Stable host-assigned actor label used on operator lifecycle events.
    pub fn actor(&self) -> &str {
        &self.grant.actor
    }
}

impl PartialEq for AnyTaskOperator {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.grant, &other.grant)
    }
}

impl Eq for AnyTaskOperator {}

impl std::fmt::Debug for AnyTaskOperator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnyTaskOperator")
            .field("actor", &self.actor())
            .finish()
    }
}

/// What an authorized operator disposition actually changed in the ledger.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AnyTaskDecision {
    /// The logical task was confirmed; its consumed entries were released.
    Confirmed { consumed: usize },
    /// The whole idle task key was released; these entries were dropped.
    Released { consumed: usize, quarantined: usize },
    /// One quarantined member was classified by the operator.
    QuarantineResolved { resolution: Resolution },
}

/// Why an explicit AnyMatching disposition was refused. Refusals change nothing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AnyTaskRefusal {
    /// The capability was not minted by this host, was revoked, or is forged.
    Unauthorized,
    /// The actor label is not a bounded ASCII audit token.
    InvalidActor,
    /// No any-click has created the shared dynamic set on this host.
    NoActiveSet,
    /// A reservation for the key is still in flight; releasing it now could
    /// let a later effect share a key with newly reselected work.
    InFlight,
    /// The key still has a quarantined member; resolve it or release the task.
    Quarantined,
    /// Confirmation needs consumed entries and no undecided member.
    NothingToConfirm,
    /// Release needs consumed or quarantined entries and no live reservation.
    NothingToRelease,
    /// The requested member is not quarantined under this task key.
    NotQuarantined,
}

fn audit_actor(actor: &str) -> bool {
    !actor.is_empty()
        && actor.len() <= 96
        && actor.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'_' | b'-' | b'.' | b':' | b'@' | b'/' | b'=' | b';' | b',' | b'[' | b']'
                )
        })
}

fn reason_name(reason: QuarantineReason) -> &'static str {
    match reason {
        QuarantineReason::Uncertain => "uncertain",
        QuarantineReason::SuccessWithoutDeviceSuccess => "success_without_device_success",
        QuarantineReason::NoDeviceReport => "no_device_report",
        QuarantineReason::Unconfirmed => "unconfirmed",
    }
}

fn resolution_name(resolution: Resolution) -> &'static str {
    match resolution {
        Resolution::Consumed => "consumed",
        Resolution::Released => "released",
    }
}

impl Host {
    /// Mint a host-local operator capability for AnyMatching task lifecycle
    /// decisions. `actor` must be a bounded ASCII audit token (at most 96 bytes).
    /// Only trusted host embedding code calls this; no model tool is registered.
    pub fn authorize_any_task_operator(
        &mut self,
        actor: &str,
    ) -> Result<AnyTaskOperator, AnyTaskRefusal> {
        if !audit_actor(actor) {
            return Err(AnyTaskRefusal::InvalidActor);
        }
        let operator = AnyTaskOperator {
            grant: Arc::new(AnyOperatorGrant {
                actor: actor.to_owned(),
            }),
        };
        self.any_operators.push(operator.clone());
        Ok(operator)
    }

    /// Revoke one previously minted operator capability. Returns whether this
    /// host had issued that exact capability. Clones of it stop working.
    pub fn revoke_any_task_operator(&mut self, operator: &AnyTaskOperator) -> bool {
        let before = self.any_operators.len();
        self.any_operators
            .retain(|issued| !Arc::ptr_eq(&issued.grant, &operator.grant));
        self.any_operators.len() != before
    }

    fn any_operator_authorized(&self, operator: &AnyTaskOperator) -> bool {
        self.any_operators
            .iter()
            .any(|issued| Arc::ptr_eq(&issued.grant, &operator.grant))
    }

    fn any_lifecycle_set(&self) -> Option<Arc<crate::targets::TargetSet>> {
        self.tools.any_lifecycle_set()
    }

    /// Read-only ledger statistics for one logical AnyMatching task. Zero with
    /// `last_active_us: None` also describes a key with no retained record.
    pub fn any_task_stats(&self, task: TaskKey) -> LedgerStats {
        self.any_lifecycle_set()
            .map_or_else(LedgerStats::default, |set| set.ledger_stats(task))
    }

    /// Quarantined members of one logical task, oldest first. Fails closed:
    /// pending entries remain until an explicit authorized resolution/release.
    pub fn any_task_quarantined(&self, task: TaskKey) -> Vec<QuarantinedMember> {
        self.any_lifecycle_set()
            .map_or_else(Vec::new, |set| set.quarantined(task))
    }

    /// Every quarantined member and its task key across the shared set, ordered
    /// by task, entry time and identity. Bounded by the set ledger limits.
    pub fn any_quarantined(&self) -> Vec<(TaskKey, QuarantinedMember)> {
        self.tools.any_quarantine_entries()
    }

    /// Confirm a logical task only after the operator has verified its effects.
    /// This releases the key (including its consumed identities), so a later
    /// invocation naming the same key starts a new logical task. It is never
    /// called automatically for a successful stream. Refused while any member is
    /// in flight or quarantined.
    pub fn any_task_confirm(
        &mut self,
        operator: &AnyTaskOperator,
        task: TaskKey,
        now: u64,
    ) -> Result<AnyTaskDecision, AnyTaskRefusal> {
        if !self.any_operator_authorized(operator) {
            return Err(AnyTaskRefusal::Unauthorized);
        }
        let Some(set) = self.any_lifecycle_set() else {
            return Err(AnyTaskRefusal::NoActiveSet);
        };
        let before = self.tools.any_quarantine_entries();
        let prior = set.ledger_stats(task);
        let confirmed = set.confirm_task(task, now);
        self.report_new_any_quarantines(&before, now);
        if confirmed {
            let consumed = prior.consumed;
            self.bus.emit(
                now,
                EventKind::Other("tool.task_confirmed".to_owned()),
                None,
                None,
                json!({
                    "actor": operator.actor(),
                    "task_scope": task.scope,
                    "task_id": task.id,
                    "consumed": consumed,
                }),
            );
            return Ok(AnyTaskDecision::Confirmed { consumed });
        }
        let after = set.ledger_stats(task);
        Err(if after.held > 0 {
            AnyTaskRefusal::InFlight
        } else if after.quarantined > 0 {
            AnyTaskRefusal::Quarantined
        } else {
            AnyTaskRefusal::NothingToConfirm
        })
    }

    /// Release an operator-confirmed-as-void task key: clears consumed and
    /// quarantined members. Fails closed while any reservation for the key is
    /// still in flight; timeouts are applied first. Releasing never replays an
    /// effect and unlike confirmation it does not claim the effect happened.
    pub fn any_task_release(
        &mut self,
        operator: &AnyTaskOperator,
        task: TaskKey,
        now: u64,
    ) -> Result<AnyTaskDecision, AnyTaskRefusal> {
        if !self.any_operator_authorized(operator) {
            return Err(AnyTaskRefusal::Unauthorized);
        }
        let Some(set) = self.any_lifecycle_set() else {
            return Err(AnyTaskRefusal::NoActiveSet);
        };
        let before = self.tools.any_quarantine_entries();
        let released = set.release_task_if_idle(task, now);
        self.report_new_any_quarantines(&before, now);
        match released {
            IdleRelease::Released {
                consumed,
                quarantined,
            } => {
                self.bus.emit(
                    now,
                    EventKind::Other("tool.task_released".to_owned()),
                    None,
                    None,
                    json!({
                        "actor": operator.actor(),
                        "task_scope": task.scope,
                        "task_id": task.id,
                        "consumed": consumed,
                        "quarantined": quarantined,
                    }),
                );
                Ok(AnyTaskDecision::Released {
                    consumed,
                    quarantined,
                })
            }
            IdleRelease::InFlight => Err(AnyTaskRefusal::InFlight),
            IdleRelease::Empty => Err(AnyTaskRefusal::NothingToRelease),
        }
    }

    /// Explicitly resolve one quarantined member after the operator has checked
    /// whether its uncertain effect happened. `Consumed` keeps the member
    /// deduplicated; `Released` permits a later explicit invocation to select it
    /// again. Neither path automatically retries or replays the effect.
    pub fn any_task_resolve_quarantine(
        &mut self,
        operator: &AnyTaskOperator,
        task: TaskKey,
        member: crate::tracking::Identity,
        resolution: Resolution,
        now: u64,
    ) -> Result<AnyTaskDecision, AnyTaskRefusal> {
        if !self.any_operator_authorized(operator) {
            return Err(AnyTaskRefusal::Unauthorized);
        }
        let Some(set) = self.any_lifecycle_set() else {
            return Err(AnyTaskRefusal::NoActiveSet);
        };
        let before = self.tools.any_quarantine_entries();
        let prior = set
            .quarantined(task)
            .into_iter()
            .find(|quarantined| quarantined.id == member);
        let outcome = set.resolve_quarantine(task, member, resolution, now);
        self.report_new_any_quarantines(&before, now);
        if !matches!(outcome, Disposition::Consumed | Disposition::Released) {
            return Err(AnyTaskRefusal::NotQuarantined);
        }
        let mut data = json!({
            "actor": operator.actor(),
            "task_scope": task.scope,
            "task_id": task.id,
            "member_namespace": member.namespace,
            "member_object": member.object,
            "member_generation": member.generation,
            "resolution": resolution_name(resolution),
        });
        if let Some(prior) = prior {
            data["reason"] = json!(reason_name(prior.reason));
            data["since_us"] = json!(prior.since_us);
        }
        self.bus.emit(
            now,
            EventKind::Other("tool.quarantine_resolved".to_owned()),
            None,
            None,
            data,
        );
        Ok(AnyTaskDecision::QuarantineResolved { resolution })
    }

    /// Host pass: refresh the accepted observation and sweep expired leases/idle
    /// keys, reporting any quarantined member that appeared. No-op until some
    /// any-click has created the one dynamic set; never creates a second ledger.
    pub(crate) fn advance_any_lifecycle(&mut self, now: u64) {
        let before = self.tools.any_quarantine_entries();
        if let Some(set) = self.any_lifecycle_set() {
            let _ = set.refresh(now);
            let _ = set.sweep(now);
        }
        self.report_new_any_quarantines(&before, now);
    }

    /// Earliest AnyMatching lease/task-TTL deadline, for `Host::next_wake_us`.
    pub(crate) fn any_lifecycle_wake_us(&self, now: u64) -> Option<u64> {
        self.tools.next_any_wake_us(now)
    }

    /// Emit exactly one `tool.quarantined` event for each member that entered
    /// quarantine since `before`. Existing entries never generate repeat noise.
    pub(crate) fn report_new_any_quarantines(
        &mut self,
        before: &[(TaskKey, QuarantinedMember)],
        now: u64,
    ) {
        let after = self.tools.any_quarantine_entries();
        for (task, member) in after {
            if before
                .iter()
                .any(|(previous_task, previous)| *previous_task == task && *previous == member)
            {
                continue;
            }
            let data: Value = json!({
                "task_scope": task.scope,
                "task_id": task.id,
                "member_namespace": member.id.namespace,
                "member_object": member.id.object,
                "member_generation": member.id.generation,
                "reason": reason_name(member.reason),
                "since_us": member.since_us,
            });
            self.bus.emit(
                now,
                EventKind::Other("tool.quarantined".to_owned()),
                None,
                None,
                data,
            );
        }
    }
}
