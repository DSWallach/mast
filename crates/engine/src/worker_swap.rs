//! Worker swaps at a turn boundary: the hard-cap proactive drain, and the
//! finishing of `swap_worker` requests that were waiting for a turn to end.
//!
//! When a worker finishes a turn and the provider it runs on has reached its
//! hard cap ([`crate::quota_broker::BrokerConfig::hard_cap_for`], with launch
//! reservations counted in what is used), the worker is moved to another
//! provider that still has room: its worktree is saved as a task checkpoint,
//! a successor continues the item, and the old chat is kept. The turn is never
//! cut short, and nothing happens when no provider has room, so a full set of
//! providers does not make workers hop.
//!
//! A worker whose turn has been held for quota past its deadline moves the
//! same way (see [`CreditFallback::move_held_turns`]).
//!
//! The drain and the `swap_worker` tool share one record per chat (see
//! [`crate::credit_fallback::SwapRequest`]): whichever asks first is carried
//! out, and a chat that already has a successor, a pending hand-off or a
//! standing role is left alone.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use mast_proto::HarnessId;
use tokio_util::sync::CancellationToken;

use crate::credit_fallback::{CreditFallback, DrainDecision, proactive_drain};
use crate::sessions::SessionsEngine;

/// The quota the drain judges against. Answers are in-memory reads; the
/// drain still asks from a blocking task so a slow source never holds the
/// session loop.
pub(crate) trait DrainQuota: Send + Sync {
    /// The used share of the provider `harness` runs on (launch reservations
    /// included) and its hard cap; `None` when the harness has no provider,
    /// nothing is read yet, or the policy pins work to its provider.
    fn used_and_cap(&self, harness: HarnessId) -> Option<(Option<f64>, Option<f64>)>;
}

/// How often waiting swaps are looked at when no session changes.
const RECHECK: Duration = Duration::from_secs(2);
/// How often turns held for quota are checked against their deadline.
const HELD_RECHECK: Duration = Duration::from_secs(30);

/// Whether `quota` says `harness` is at its hard cap.
fn at_hard_cap(quota: &dyn DrainQuota, harness: HarnessId) -> bool {
    quota.used_and_cap(harness).is_some_and(|(used, cap)| proactive_drain(used, cap) == DrainDecision::FinishTurnThenSwap)
}

/// Watch worker turns for the drain and finish waiting swaps. Ends with `cancel`.
pub(crate) fn start(
    fallback: CreditFallback, sessions: SessionsEngine, quota: Arc<dyn DrainQuota>, cancel: CancellationToken,
) {
    let mut rx = sessions.watch_sessions();
    // Chats mid-turn at start only set the baseline: a boundary is a turn
    // that completes after this loop started watching.
    let mut completed: HashMap<String, Option<String>> = rx.borrow().iter()
        .map(|session| (session.chat_id.clone(), session.last_completed_turn.clone()))
        .collect();
    // A chat that appears later and already shows a completed turn finished
    // its first turn between two looks: that is a boundary too.
    tokio::spawn(async move {
        let mut recheck = tokio::time::interval(RECHECK);
        recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut woke = true;
        let mut held_since = HashMap::new();
        let mut held_checked: Option<tokio::time::Instant> = None;
        loop {
            if cancel.is_cancelled() { return; }
            for chat in fallback.pending_swaps() {
                fallback.finish_pending_swap(&chat).await;
            }
            if held_checked.is_none_or(|at| at.elapsed() >= HELD_RECHECK) {
                fallback.move_held_turns(&mut held_since).await;
                held_checked = Some(tokio::time::Instant::now());
            }
            if woke {
                let boundaries: Vec<String> = rx.borrow().iter().filter_map(|session| {
                    let before = completed.insert(session.chat_id.clone(), session.last_completed_turn.clone());
                    let advanced = before.is_none_or(|old| old != session.last_completed_turn);
                    (session.last_completed_turn.is_some() && advanced).then(|| session.chat_id.clone())
                }).collect();
                for chat in boundaries {
                    drain_at_boundary(&fallback, &quota, &chat).await;
                }
            }
            tokio::select! {
                _ = cancel.cancelled() => return,
                changed = rx.changed() => { if changed.is_err() { return; } woke = true; }
                _ = recheck.tick() => { woke = false; }
            }
        }
    });
}

/// A worker's turn just ended: swap it if its provider is at the hard cap.
async fn drain_at_boundary(fallback: &CreditFallback, quota: &Arc<dyn DrainQuota>, chat: &str) {
    let (blocking_fallback, blocking_quota, blocking_chat) = (fallback.clone(), quota.clone(), chat.to_owned());
    let plan = tokio::task::spawn_blocking(move || {
        let harness = blocking_fallback.chat_harness(&blocking_chat)?;
        at_hard_cap(blocking_quota.as_ref(), harness).then(|| blocking_fallback.drain_plan(&blocking_chat)).flatten()
    }).await.ok().flatten();
    let Some(request) = plan else { return };
    match fallback.request_swap(chat, request, false).await {
        Ok(outcome) => tracing::info!(%chat, ?outcome, "hard-cap drain swapped a worker"),
        Err(error) => tracing::warn!(%chat, %error, "hard-cap drain could not swap a worker"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed(Option<(Option<f64>, Option<f64>)>);

    impl DrainQuota for Fixed {
        fn used_and_cap(&self, _: HarnessId) -> Option<(Option<f64>, Option<f64>)> { self.0 }
    }

    #[test]
    fn the_drain_waits_for_a_reading_and_the_cap() {
        let at = |reading| at_hard_cap(&Fixed(reading), HarnessId::ClaudeCode);
        assert!(!at(None), "an unmonitored provider never drains");
        assert!(!at(Some((None, Some(0.7)))), "no reading yet");
        assert!(!at(Some((Some(0.69), Some(0.7)))));
        assert!(at(Some((Some(0.7), Some(0.7)))));
        assert!(at(Some((Some(0.95), Some(0.7)))));
        assert!(!at(Some((Some(0.95), None))));
        assert!(!at(Some((Some(f64::NAN), Some(0.7)))));
    }
}
