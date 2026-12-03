//! Capture a quota decision at the provider submission boundary. Doc-backed
//! callers leave held work in the original queue and pass its delivery id
//! so admission and the existing crash/replay claim are committed together.

use mast_sync::{DocsStore, QuotaAttemptRecord, QuotaAttemptState, QuotaWrite};
use serde::Serialize;

use crate::EngineError;
use crate::quota_broker::{
    AccountAdmission, AdmissionVerdict, ProbeAccount, Provider, QuotaBroker, Source,
};

tokio::task_local! {
    /// The delivery command is consumed in the same transaction as a new
    /// provider attempt. Capture it before spawning the driver's task.
    pub(crate) static DELIVERY_COMMAND: String;
}

pub struct SubmissionAttempt<'a> {
    pub attempt_id: &'a str,
    pub operation_id: &'a str,
    pub chat_id: &'a str,
    pub command_id: Option<&'a str>,
    /// Who started the turn. A `User` turn is never held by a cap.
    pub origin: mast_proto::TurnOrigin,
    /// The chat's job, which sizes an agent-led turn's reservation. A `User`
    /// turn is sized as a user message whatever the job.
    pub job: crate::quota_costs::TurnKind,
}

#[derive(Debug, PartialEq)]
pub enum SubmissionQuota {
    Proceed { reservation: Option<u64> },
    Hold(AccountAdmission),
    /// A user-typed turn the broker would have held. It is claimed and sent
    /// on the chat's own route; the admission says what was overridden, so
    /// the caller can show a non-blocking warning.
    UserOverride(AccountAdmission),
    AlreadyClaimed,
}

/// The login a submission runs on and what is known about verifying it.
pub struct AccountRoute {
    pub source: Source,
    pub account: Option<ProbeAccount>,
    /// Why `account` is `None`, when the caller can say.
    pub unverified_because: Option<AdmissionVerdict>,
    /// The login's label for the receipt, never an email or a token.
    pub login: Option<String>,
}

impl AccountRoute {
    pub fn default_login(account: Option<ProbeAccount>) -> Self {
        Self {
            source: Source::Default,
            account,
            unverified_because: None,
            login: Some("Default login".into()),
        }
    }
}

#[derive(Serialize)]
struct Receipt<'a> {
    provider: &'static str,
    /// `default` or `managed:<id>`; never a pool hash.
    source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    login: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    recovery: Option<&'static str>,
    admission: &'a AccountAdmission,
}

/// Called under the chat's dispatch lock, immediately before a new provider
/// submit. `route.account` must describe the credentials the harness will use.
/// An already claimed submit is a replay and does not ask the broker again.
pub fn claim_submission(
    broker: &QuotaBroker,
    store: &DocsStore,
    attempt: &SubmissionAttempt<'_>,
    provider: Provider,
    route: &AccountRoute,
    model: Option<&str>,
    estimated_share: f32,
) -> Result<SubmissionQuota, EngineError> {
    if store.quota_attempt_state(attempt.attempt_id)? == Some(QuotaAttemptState::Claimed) {
        return Ok(SubmissionQuota::AlreadyClaimed);
    }
    let operation_id = store.quota_operation(attempt.chat_id, attempt.operation_id)?;
    let checked = broker.dispatch_on_source_for_model(
        provider,
        &route.source,
        route.account,
        route.unverified_because,
        model,
        estimated_share,
    );
    // A turn the user typed is never held: with no reservation it is claimed
    // all the same and goes out on its own route.
    let user_turn = attempt.origin == mast_proto::TurnOrigin::User;
    let write = || -> Result<QuotaWrite, EngineError> {
        let receipt = serde_json::to_string(&Receipt {
            provider: provider.slug(),
            source: route.source.key(),
            model: model.map(str::trim).filter(|m| !m.is_empty()),
            login: route.login.as_deref(),
            recovery: checked.verdict.recovery(),
            admission: &checked,
        })
        .map_err(|error| EngineError::Other(format!("quota receipt serialization: {error}")))?;
        let record = QuotaAttemptRecord {
            attempt_id: attempt.attempt_id,
            operation_id: operation_id.as_deref().unwrap_or(attempt.operation_id),
            chat_id: attempt.chat_id,
            receipt: &receipt,
        };
        if checked.admitted() || user_turn {
            Ok(store.claim_quota_attempt_checked(&record, attempt.command_id)?)
        } else {
            Ok(store.save_quota_hold_checked(&record)?)
        }
    };
    let written = write();
    match (written, checked.reservation) {
        (Ok(QuotaWrite::Written), reservation) if checked.admitted() => {
            Ok(SubmissionQuota::Proceed { reservation })
        }
        // Not admitted, so the broker reserved nothing; the user's turn is
        // claimed all the same and the caller shows a warning.
        (Ok(QuotaWrite::Written), _) if user_turn => Ok(SubmissionQuota::UserOverride(checked)),
        (Ok(QuotaWrite::Written), _) => Ok(SubmissionQuota::Hold(checked)),
        (refused, reservation) => {
            if let Some(reservation) = reservation {
                broker.release(reservation);
            }
            match refused? {
                QuotaWrite::Mismatch => Err(EngineError::QuotaMismatch),
                _ => Ok(SubmissionQuota::AlreadyClaimed),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quota_broker::{
        AdmissionVerdict, BrokerConfig, LocalUsageFallback, MockClock, ProbeError, ProbeReading,
        UsageProbe,
    };

    struct ControlledProbe(ProbeAccount);

    impl UsageProbe for ControlledProbe {
        fn probe(&self, _: Provider) -> Result<ProbeReading, ProbeError> {
            Ok(ProbeReading {
                windows: vec![mast_proto::ScopedUsageWindow {
                    used_fraction: 0.82,
                    ..Default::default()
                }],
                credit_budget_fraction: None,
            })
        }

        fn probe_bound(
            &self,
            provider: Provider,
        ) -> Result<(ProbeReading, Option<ProbeAccount>), ProbeError> {
            self.probe(provider).map(|reading| (reading, Some(self.0)))
        }
    }

    struct NoEstimate;

    impl LocalUsageFallback for NoEstimate {
        fn local_fraction(&self, _: Provider) -> Option<f32> {
            None
        }
    }

    #[test]
    fn submission_replay_is_free_and_a_new_attempt_on_the_same_chat_is_gated() {
        let dir = tempfile::tempdir().unwrap();
        let store = DocsStore::open(dir.path()).unwrap();
        let account = ProbeAccount::new([1; 32], [2; 32]);
        let provider = Provider::ClaudeCode;
        let broker = QuotaBroker::new(
            BrokerConfig::default(),
            Box::new(MockClock::new(chrono::Utc::now())),
            Box::new(ControlledProbe(account)),
            Box::new(NoEstimate),
        )
        .unwrap();
        let first = SubmissionAttempt {
            attempt_id: "first-attempt",
            operation_id: "operation",
            chat_id: "same-chat",
            command_id: Some("command"),
            origin: mast_proto::TurnOrigin::Agent,
            job: crate::quota_costs::TurnKind::Worker,
        };
        let new_turn = SubmissionAttempt {
            attempt_id: "new-attempt",
            operation_id: "new-operation",
            chat_id: first.chat_id,
            command_id: Some("new-command"),
            origin: mast_proto::TurnOrigin::Agent,
            job: crate::quota_costs::TurnKind::Worker,
        };
        let submit = |store: &DocsStore, attempt: &SubmissionAttempt<'_>| {
            claim_submission(
                &broker,
                store,
                attempt,
                provider,
                &AccountRoute::default_login(Some(account)),
                None,
                0.02,
            )
            .unwrap()
        };

        assert!(matches!(
            submit(&store, &first),
            SubmissionQuota::Hold(AccountAdmission {
                verdict: AdmissionVerdict::ReadingMissing,
                ..
            })
        ));
        assert!(!store.is_processed("command").unwrap());
        assert_eq!(broker.reservations_issued(), 0);

        broker.set_orchestration_active(true);
        broker.poll_due();
        assert!(matches!(
            submit(&store, &first),
            SubmissionQuota::Proceed { .. }
        ));
        assert!(store.is_processed("command").unwrap());
        assert_eq!(broker.reservations_issued(), 1);
        drop(store);
        let store = DocsStore::open(dir.path()).unwrap();

        assert_eq!(submit(&store, &first), SubmissionQuota::AlreadyClaimed);
        assert_eq!(broker.reservations_issued(), 1);
        assert!(matches!(
            submit(&store, &new_turn),
            SubmissionQuota::Hold(AccountAdmission {
                verdict: AdmissionVerdict::Capped,
                ..
            })
        ));
        assert_eq!(broker.reservations_issued(), 1);
        assert!(!store.is_processed("new-command").unwrap());
    }
}
