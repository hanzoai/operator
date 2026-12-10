//! Hanzo HA v1 consensus-backed lease fencing and declarative site/service
//! reconciliation hooks for `hanzoai/operator`.
//!
//! Mirrors the canonical wire/epoch invariants of `github.com/hanzoai/ha`
//! (`ha.EpochFence`, `lease.WriterLease`, `quasarha.LeaseCertificate`) so the
//! Rust operator interoperates with Quasar consensus and Kine CAS leases:
//!
//! - Monotonic fencing epochs per resource/site key: regressive epochs and
//!   same-epoch owner conflicts (split-brain) are rejected fail-closed.
//! - Declarative site/service reconciliation hooks are gated behind active
//!   operator lease ownership AND monotonic epoch verification.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Annotation key written onto `coordination.k8s.io/v1` Lease objects and
/// reconciled site/service objects to propagate the monotonic HA fencing epoch.
pub const HA_EPOCH_ANNOTATION: &str = "ha.hanzo.ai/epoch";

/// Annotation key carrying an optional Quasar ML-DSA-65 certificate digest
/// attesting the operator lease grant.
pub const HA_QUASAR_CERT_ANNOTATION: &str = "ha.hanzo.ai/quasar-cert-digest";

/// Errors returned when a fencing or reconciliation guard fails closed.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum FenceError {
    #[error("ha fence: invalid token (empty key/holder or zero epoch)")]
    InvalidToken,
    #[error("ha fence: stale epoch {observed} < active {active} for key {key}")]
    StaleEpoch {
        key: String,
        observed: u64,
        active: u64,
    },
    #[error("ha fence: owner conflict at epoch {epoch} for key {key} (active={active_holder}, got={holder})")]
    OwnerConflict {
        key: String,
        epoch: u64,
        active_holder: String,
        holder: String,
    },
    #[error("ha fence: operator does not hold active consensus lease (fail-closed)")]
    NotLeader,
}

/// Wire-compatible projection of `github.com/hanzoai/ha/lease.WriterLease` /
/// `ha.Lease` for cross-language (Go ↔ Rust) coordination via Kine/Quasar.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FencingToken {
    pub key: String,
    pub holder: String,
    pub epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quasar_cert_digest: Option<String>,
}

#[derive(Clone, Debug)]
struct Admitted {
    holder: String,
    epoch: u64,
}

/// Thread-safe monotonic fencing guard matching `github.com/hanzoai/ha.EpochFence`.
///
/// Invariants:
/// 1. Epoch must be strictly positive (`>= 1`).
/// 2. For any key, epoch is monotonically non-decreasing; any lower epoch is
///    rejected with [`FenceError::StaleEpoch`].
/// 3. Changing holder requires a strictly higher epoch; a different holder at
///    the same epoch is rejected with [`FenceError::OwnerConflict`].
#[derive(Clone, Default)]
pub struct EpochFence {
    inner: Arc<Mutex<HashMap<String, Admitted>>>,
}

impl EpochFence {
    pub fn new() -> Self {
        Self::default()
    }

    /// Admit `token` iff it obeys strict monotonic epoch and single-owner rules.
    pub fn admit(&self, token: &FencingToken) -> Result<(), FenceError> {
        if token.key.trim().is_empty() || token.holder.trim().is_empty() || token.epoch == 0 {
            return Err(FenceError::InvalidToken);
        }
        let mut map = self.inner.lock().expect("epoch fence mutex poisoned");
        if let Some(cur) = map.get(&token.key) {
            if token.epoch < cur.epoch {
                return Err(FenceError::StaleEpoch {
                    key: token.key.clone(),
                    observed: token.epoch,
                    active: cur.epoch,
                });
            }
            if token.epoch == cur.epoch && token.holder != cur.holder {
                return Err(FenceError::OwnerConflict {
                    key: token.key.clone(),
                    epoch: token.epoch,
                    active_holder: cur.holder.clone(),
                    holder: token.holder.clone(),
                });
            }
        }
        map.insert(
            token.key.clone(),
            Admitted {
                holder: token.holder.clone(),
                epoch: token.epoch,
            },
        );
        Ok(())
    }

    /// Return the highest admitted epoch for `key`, if any.
    pub fn high_water(&self, key: &str) -> Option<u64> {
        self.inner
            .lock()
            .expect("epoch fence mutex poisoned")
            .get(key)
            .map(|a| a.epoch)
    }
}

/// Kind of declarative workload target reconciled by the operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TargetKind {
    Site,
    Service,
}

/// Declarative site/service reconciliation event passed to registered HA hooks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileTarget {
    pub kind: TargetKind,
    pub namespace: String,
    pub name: String,
    pub generation: i64,
}

/// Hook invoked around declarative site/service reconciliation once the
/// operator's consensus lease and monotonic fencing epoch are verified.
pub trait ReconcileHook: Send + Sync {
    /// Human-readable hook name for logs and diagnostics.
    fn name(&self) -> &str;
    /// Called immediately before applying declarative state for `target` under
    /// the verified `token`. Returning `Err` aborts the mutation fail-closed.
    fn before_reconcile(
        &self,
        target: &ReconcileTarget,
        token: &FencingToken,
    ) -> Result<(), String>;
    /// Called after a declarative reconciliation succeeds.
    fn after_reconcile(&self, _target: &ReconcileTarget, _token: &FencingToken) {}
}

/// Lease- and epoch-gated dispatcher for declarative site/service reconciliation
/// hooks. Ensures no hook runs unless this operator replica holds the active
/// consensus lease AND its fencing epoch is admitted by [`EpochFence`].
#[derive(Clone)]
pub struct ReconcileGuard {
    lease_key: String,
    identity: String,
    is_leader: Arc<AtomicBool>,
    epoch: Arc<AtomicU64>,
    fence: EpochFence,
    hooks: Arc<Mutex<Vec<Arc<dyn ReconcileHook>>>>,
}

impl ReconcileGuard {
    pub fn new(
        lease_key: impl Into<String>,
        identity: impl Into<String>,
        is_leader: Arc<AtomicBool>,
        epoch: Arc<AtomicU64>,
    ) -> Self {
        Self {
            lease_key: lease_key.into(),
            identity: identity.into(),
            is_leader,
            epoch,
            fence: EpochFence::new(),
            hooks: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Register a declarative site/service reconciliation hook.
    pub fn register_hook(&self, hook: Arc<dyn ReconcileHook>) {
        self.hooks
            .lock()
            .expect("reconcile hooks mutex poisoned")
            .push(hook);
    }

    /// Return the underlying monotonic [`EpochFence`].
    pub fn fence(&self) -> &EpochFence {
        &self.fence
    }

    /// Verify active lease ownership and monotonic epoch, returning a fresh
    /// [`FencingToken`] safe to stamp onto downstream declarative mutations.
    pub fn current_token(&self) -> Result<FencingToken, FenceError> {
        if !self.is_leader.load(Ordering::Acquire) {
            return Err(FenceError::NotLeader);
        }
        let ep = self.epoch.load(Ordering::Acquire);
        let token = FencingToken {
            key: self.lease_key.clone(),
            holder: self.identity.clone(),
            epoch: ep,
            quasar_cert_digest: None,
        };
        self.fence.admit(&token)?;
        Ok(token)
    }

    /// Execute `reconcile_fn` for `target` wrapped in `before_reconcile` and
    /// `after_reconcile` hooks, gated fail-closed by active lease ownership and
    /// monotonic epoch fencing.
    pub fn run_fenced<F, T>(&self, target: &ReconcileTarget, reconcile_fn: F) -> Result<T, String>
    where
        F: FnOnce(&FencingToken) -> Result<T, String>,
    {
        let token = self.current_token().map_err(|e| e.to_string())?;
        let hooks: Vec<Arc<dyn ReconcileHook>> = self
            .hooks
            .lock()
            .expect("reconcile hooks mutex poisoned")
            .clone();

        for h in &hooks {
            h.before_reconcile(target, &token)?;
        }
        let result = reconcile_fn(&token)?;
        for h in &hooks {
            h.after_reconcile(target, &token);
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct RecordingHook {
        before_calls: AtomicUsize,
        after_calls: AtomicUsize,
        last_epoch: AtomicU64,
        fail_before: AtomicBool,
    }

    impl RecordingHook {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                before_calls: AtomicUsize::new(0),
                after_calls: AtomicUsize::new(0),
                last_epoch: AtomicU64::new(0),
                fail_before: AtomicBool::new(false),
            })
        }
    }

    impl ReconcileHook for RecordingHook {
        fn name(&self) -> &str {
            "recording-site-service-hook"
        }

        fn before_reconcile(
            &self,
            _target: &ReconcileTarget,
            token: &FencingToken,
        ) -> Result<(), String> {
            self.before_calls.fetch_add(1, Ordering::SeqCst);
            self.last_epoch.store(token.epoch, Ordering::SeqCst);
            if self.fail_before.load(Ordering::SeqCst) {
                return Err("hook rejected declarative mutation".to_string());
            }
            Ok(())
        }

        fn after_reconcile(&self, _target: &ReconcileTarget, _token: &FencingToken) {
            self.after_calls.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn epoch_fence_enforces_monotonicity_and_single_owner() {
        let fence = EpochFence::new();

        // Zero epoch rejected.
        assert_eq!(
            fence.admit(&FencingToken {
                key: "operator/leader".into(),
                holder: "op-a".into(),
                epoch: 0,
                quasar_cert_digest: None,
            }),
            Err(FenceError::InvalidToken)
        );

        // Epoch 1 admitted for op-a.
        assert!(fence
            .admit(&FencingToken {
                key: "operator/leader".into(),
                holder: "op-a".into(),
                epoch: 1,
                quasar_cert_digest: None,
            })
            .is_ok());

        // Same owner renewal at epoch 1 is valid.
        assert!(fence
            .admit(&FencingToken {
                key: "operator/leader".into(),
                holder: "op-a".into(),
                epoch: 1,
                quasar_cert_digest: None,
            })
            .is_ok());

        // Split-brain: different owner at same epoch 1 rejected.
        assert_eq!(
            fence.admit(&FencingToken {
                key: "operator/leader".into(),
                holder: "op-b".into(),
                epoch: 1,
                quasar_cert_digest: None,
            }),
            Err(FenceError::OwnerConflict {
                key: "operator/leader".into(),
                epoch: 1,
                active_holder: "op-a".into(),
                holder: "op-b".into(),
            })
        );

        // Handoff to op-b at strictly higher epoch 2 succeeds.
        assert!(fence
            .admit(&FencingToken {
                key: "operator/leader".into(),
                holder: "op-b".into(),
                epoch: 2,
                quasar_cert_digest: None,
            })
            .is_ok());
        assert_eq!(fence.high_water("operator/leader"), Some(2));

        // Stale epoch 1 from deposed op-a is rejected.
        assert_eq!(
            fence.admit(&FencingToken {
                key: "operator/leader".into(),
                holder: "op-a".into(),
                epoch: 1,
                quasar_cert_digest: None,
            }),
            Err(FenceError::StaleEpoch {
                key: "operator/leader".into(),
                observed: 1,
                active: 2,
            })
        );
    }

    #[test]
    fn reconcile_guard_fails_closed_when_not_leader_or_stale_epoch() {
        let is_leader = Arc::new(AtomicBool::new(false));
        let epoch = Arc::new(AtomicU64::new(1));
        let guard = ReconcileGuard::new(
            "hanzo-operator-leader",
            "op-1",
            is_leader.clone(),
            epoch.clone(),
        );
        let hook = RecordingHook::new();
        guard.register_hook(hook.clone());

        let target = ReconcileTarget {
            kind: TargetKind::Site,
            namespace: "hanzo".into(),
            name: "cloud-site".into(),
            generation: 3,
        };

        // Standby replica must fail closed without invoking hooks or reconcile_fn.
        let mut ran = false;
        let err = guard
            .run_fenced(&target, |_| {
                ran = true;
                Ok(())
            })
            .unwrap_err();
        assert!(err.contains("does not hold active consensus lease"));
        assert!(!ran);
        assert_eq!(hook.before_calls.load(Ordering::SeqCst), 0);

        // Acquire leadership at epoch 2: hooks and reconcile_fn run with token.epoch == 2.
        epoch.store(2, Ordering::Release);
        is_leader.store(true, Ordering::Release);
        let applied_epoch = guard
            .run_fenced(&target, |tok| Ok(tok.epoch))
            .expect("leader with valid epoch should reconcile");
        assert_eq!(applied_epoch, 2);
        assert_eq!(hook.before_calls.load(Ordering::SeqCst), 1);
        assert_eq!(hook.after_calls.load(Ordering::SeqCst), 1);
        assert_eq!(hook.last_epoch.load(Ordering::SeqCst), 2);

        // Regressive epoch 1 is rejected fail-closed even if is_leader flag is still true.
        epoch.store(1, Ordering::Release);
        let stale_err = guard
            .run_fenced(&target, |_| Ok(()))
            .expect_err("regressive epoch must fail closed");
        assert!(stale_err.contains("stale epoch"));
        assert_eq!(hook.before_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn reconcile_hook_can_abort_declarative_service_mutation() {
        let is_leader = Arc::new(AtomicBool::new(true));
        let epoch = Arc::new(AtomicU64::new(4));
        let guard = ReconcileGuard::new("hanzo-operator-leader", "op-1", is_leader, epoch);
        let hook = RecordingHook::new();
        hook.fail_before.store(true, Ordering::SeqCst);
        guard.register_hook(hook.clone());

        let svc = ReconcileTarget {
            kind: TargetKind::Service,
            namespace: "hanzo".into(),
            name: "cloud-api".into(),
            generation: 1,
        };

        let mut mutated = false;
        let err = guard
            .run_fenced(&svc, |_| {
                mutated = true;
                Ok(())
            })
            .unwrap_err();
        assert!(err.contains("hook rejected"));
        assert!(!mutated);
        assert_eq!(hook.before_calls.load(Ordering::SeqCst), 1);
        assert_eq!(hook.after_calls.load(Ordering::SeqCst), 0);
    }
}
