//! Cached model prices in the details panel.
//!
//! Every project and item page shows a read-only "Prices synced <date>" chip,
//! and the Space root's Default models section has a "Re-fetch pricing" button.
//! Both talk to the engine that owns the Space (`GetPricingStatus` and
//! `RefetchPricing`); the date is when that engine last got a price list.
use gpui::Context;
use serde_json::Value;

use super::WorkItemDetails;

#[derive(Default)]
pub(super) struct PricingState {
    /// The (Space, device) the status was requested for.
    requested_for: Option<(String, Option<String>)>,
    status: Option<Value>,
    /// Bumped per request so a late reply for an old Space is dropped.
    generation: u64,
    refetching: bool,
    message: Option<String>,
}

/// "Prices synced 2027-01-15", or that no list has been fetched yet.
pub(super) fn synced_label(status: Option<&Value>) -> String {
    let fetched = status
        .and_then(|status| status["fetched_at_ms"].as_i64())
        .and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis);
    match fetched {
        Some(at) => format!("Prices synced {}", at.with_timezone(&chrono::Local).format("%Y-%m-%d")),
        None => "Prices not synced".into(),
    }
}

/// What a `RefetchPricing` reply says happened.
pub(super) fn outcome_message(reply: &Value) -> String {
    let outcome = &reply["outcome"];
    match outcome["result"].as_str() {
        Some("updated") => format!("Prices updated ({} models).", outcome["models"].as_u64().unwrap_or(0)),
        Some("failed") => format!(
            "Re-fetch failed: {}. Keeping the last prices.",
            outcome["error"].as_str().unwrap_or("unknown error")
        ),
        Some("already_fetching") => "Another fetch is already running.".into(),
        _ => "Prices are up to date.".into(),
    }
}

impl WorkItemDetails {
    fn pricing_target(&self, cx: &Context<Self>) -> Option<String> {
        self.state.read(cx).space_row(&self.space_id).map(|space| space.device_id.clone())
    }

    pub(super) fn ensure_pricing_status(&mut self, cx: &mut Context<Self>) {
        let wanted = (self.space_id.clone(), self.pricing_target(cx));
        if self.pricing.requested_for.as_ref() == Some(&wanted) {
            return;
        }
        self.pricing.requested_for = Some(wanted.clone());
        self.pricing.status = None;
        self.pricing.generation += 1;
        let generation = self.pricing.generation;
        let task = self.state.read(cx).work_outline_actions().pricing_status(wanted.1);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.pricing.generation == generation {
                    this.pricing.status = result.ok();
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn refetch_pricing(&mut self, cx: &mut Context<Self>) {
        if self.pricing.refetching {
            return;
        }
        self.pricing.refetching = true;
        self.pricing.message = None;
        let task = self.state.read(cx).work_outline_actions().refetch_pricing(self.pricing_target(cx));
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.pricing.refetching = false;
                match result {
                    Ok(reply) => {
                        this.pricing.message = Some(outcome_message(&reply));
                        if let Some(status) = reply.get("status") {
                            this.pricing.status = Some(status.clone());
                        }
                    }
                    Err(error) => this.pricing.message = Some(error.message),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// The local date the last price list was fetched, once there is one.
    pub(super) fn price_sync_date(&self) -> Option<String> {
        let at = self.pricing.status.as_ref()?["fetched_at_ms"].as_i64()?;
        let at = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(at)?;
        Some(at.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string())
    }

    pub(super) fn price_refetching(&self) -> bool {
        self.pricing.refetching
    }

    /// What the last re-fetch said happened.
    pub(super) fn price_message(&self) -> Option<&str> {
        self.pricing.message.as_deref()
    }
}

#[cfg(feature = "snapshot")]
impl WorkItemDetails {
    /// Show a price list synced at `fetched_at_ms`, so the preview needs no engine.
    pub(crate) fn set_preview_prices_synced(&mut self, fetched_at_ms: i64, cx: &mut Context<Self>) {
        self.pricing.requested_for = Some((self.space_id.clone(), self.pricing_target(cx)));
        self.pricing.status = Some(serde_json::json!({ "fetched_at_ms": fetched_at_ms }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_chip_names_the_sync_date_or_says_there_is_none() {
        assert_eq!(synced_label(None), "Prices not synced");
        assert_eq!(synced_label(Some(&json!({"fetched_at_ms": null}))), "Prices not synced");
        // Noon UTC keeps the local date within a day of the same calendar date anywhere.
        let label = synced_label(Some(&json!({"fetched_at_ms": 1_800_000_000_000_i64})));
        assert!(label.starts_with("Prices synced 2027-01-"), "{label}");
    }

    #[test]
    fn a_failed_refetch_says_the_last_prices_stay() {
        assert_eq!(
            outcome_message(&json!({"outcome": {"result": "failed", "error": "timeout"}})),
            "Re-fetch failed: timeout. Keeping the last prices."
        );
        assert_eq!(
            outcome_message(&json!({"outcome": {"result": "updated", "models": 12}})),
            "Prices updated (12 models)."
        );
        assert_eq!(
            outcome_message(&json!({"outcome": {"result": "already_fetching"}})),
            "Another fetch is already running."
        );
    }
}
