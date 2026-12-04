//! What one turn is expected to spend, by job kind and model, and what that
//! is as a share of each provider usage window.
//!
//! Every number to tune is in the tables below. How they were derived, with
//! the data, is in `docs/design/quota-turn-costs.md`.
//!
//! The broker's unit is a share of the provider's 5-hour window (the
//! reference window). [`turn_cost`] gives a turn's cost in that unit, and
//! [`window_share`] converts it to any other window by the ratio of the two
//! windows' capacities. A provider that has no 5-hour window, like Claude on
//! the current plan, still has a reference capacity; it cancels out of every
//! window it does have.

use mast_proto::UsageWindowScope;

use crate::quota_broker::Provider;

/// The job a provider turn belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnKind {
    /// A task worker: implementer, test or doc writer.
    Worker,
    Lead,
    Coordinator,
    Manager,
    Reviewer,
    Verifier,
    /// A message the user typed, in any chat.
    UserMessage,
    /// A message delivered into a turn that is already running.
    Steer,
    /// Optional provider work such as a chat title.
    Optional,
}

/// What a launch is charged: a share of the 5-hour window already sized for
/// one provider, or a kind of turn sized for whichever provider takes it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LaunchCost {
    Share(f32),
    Turn(TurnKind),
}

impl LaunchCost {
    /// The cost on `provider` running `model`, as a share of its 5-hour window.
    pub(crate) fn on(self, provider: Provider, model: Option<&str>) -> f32 {
        match self {
            LaunchCost::Share(share) => share,
            LaunchCost::Turn(kind) => turn_cost(provider, kind, model),
        }
    }
}

impl From<f32> for LaunchCost {
    fn from(share: f32) -> Self {
        LaunchCost::Share(share)
    }
}

impl From<TurnKind> for LaunchCost {
    fn from(kind: TurnKind) -> Self {
        LaunchCost::Turn(kind)
    }
}

/// Expected spend of one turn of each kind, in USD at Claude Sonnet 5.5 list
/// prices (Sonnet-equivalent USD). The 85th percentile of the turns Mast ran
/// from 2026-11 to 2026-12-03, repriced at Sonnet rates.
const TURN_COSTS: [(TurnKind, f32); 9] = [
    (TurnKind::Worker, 0.54),
    (TurnKind::Lead, 0.41),
    // No separate data: coordinators were counted with leads.
    (TurnKind::Coordinator, 0.41),
    (TurnKind::Manager, 0.43),
    (TurnKind::Reviewer, 0.39),
    (TurnKind::Verifier, 0.39),
    (TurnKind::UserMessage, 0.62),
    (TurnKind::Steer, 0.17),
    // Not measured: one short call.
    (TurnKind::Optional, 0.02),
];

/// How much a model's turn costs against its provider's limits, relative to
/// the same turn on Sonnet. Matched on a whole token of the model id.
const MODEL_FACTORS: [(Provider, &str, f32); 8] = [
    (Provider::ClaudeCode, "haiku", 0.074),
    (Provider::ClaudeCode, "sonnet", 1.0),
    (Provider::ClaudeCode, "opus", 2.0),
    // 3.82x Sonnet's price for the same tokens, and Fable spend counts
    // about twice its price against the weekly limit.
    (Provider::ClaudeCode, "fable", 7.6),
    (Provider::Codex, "luna", 0.05),
    (Provider::Codex, "terra", 0.5),
    (Provider::Codex, "sol", 1.0),
    (Provider::Codex, "astra", 4.0),
];

/// Factor for a model the table does not name, or no model. Claude's
/// default may be Opus.
const DEFAULT_MODEL_FACTOR: [(Provider, f32); 3] = [
    (Provider::Antigravity, 1.0),
    (Provider::ClaudeCode, 2.0),
    (Provider::Codex, 1.0),
];

/// Hours in the reference window.
const REFERENCE_HOURS: f32 = 5.0;
const WEEK_HOURS: f32 = 168.0;

/// What a provider's windows hold, in Sonnet-equivalent USD after the model
/// factor.
struct Capacity {
    provider: Provider,
    /// The 5-hour window.
    reference: f32,
    /// The 7-day window.
    week: f32,
    /// Share of the week a model-scoped weekly window allows, by family.
    family_allowances: &'static [(&'static str, f32)],
}

const CAPACITIES: [Capacity; 3] = [
    // Not measured: keeps the old 2% of 5 hours and 0.2% of a week for a
    // worker turn.
    Capacity { provider: Provider::Antigravity, reference: 27.0, week: 270.0, family_allowances: &[] },
    // Measured weekly. There is no 5-hour window on this plan; a week is
    // taken as 7.3 of them, as measured on Codex.
    Capacity {
        provider: Provider::ClaudeCode,
        reference: 730.0,
        week: 5320.0,
        family_allowances: &[("fable", 0.5)],
    },
    // Measured from Codex session logs (ChatGPT Plus).
    Capacity { provider: Provider::Codex, reference: 6.9, week: 50.0, family_allowances: &[] },
];

fn capacity(provider: Provider) -> &'static Capacity {
    CAPACITIES
        .iter()
        .find(|c| c.provider == provider)
        .expect("every provider has a capacity")
}

fn kind_usd(kind: TurnKind) -> f32 {
    TURN_COSTS
        .iter()
        .find(|(k, _)| *k == kind)
        .map(|(_, usd)| *usd)
        .expect("every turn kind has a cost")
}

fn tokens(s: &str) -> impl Iterator<Item = String> + '_ {
    s.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(|t| t.to_ascii_lowercase())
}

/// The model's factor from [`MODEL_FACTORS`], or `None` for a model the table
/// does not name.
pub(crate) fn known_model_factor(provider: Provider, model: &str) -> Option<f32> {
    tokens(model).find_map(|token| {
        MODEL_FACTORS
            .iter()
            .find(|(p, name, _)| *p == provider && *name == token)
            .map(|(_, _, factor)| *factor)
    })
}

pub(crate) fn model_factor(provider: Provider, model: Option<&str>) -> f32 {
    model
        .and_then(|model| known_model_factor(provider, model))
        .unwrap_or_else(|| {
            DEFAULT_MODEL_FACTOR
                .iter()
                .find(|(p, _)| *p == provider)
                .map_or(1.0, |(_, factor)| *factor)
        })
}

/// A turn's expected cost as a share of the provider's 5-hour window.
pub(crate) fn turn_cost(provider: Provider, kind: TurnKind, model: Option<&str>) -> f32 {
    kind_usd(kind) * model_factor(provider, model) / capacity(provider).reference
}

/// The length of a window from its label, or `None` when the label does not
/// say.
pub(crate) fn window_hours(label: &str) -> Option<f32> {
    let l = label.to_ascii_lowercase();
    let has = |needle: &str| l.contains(needle);
    let token = |names: &[&str]| tokens(&l).any(|t| names.contains(&t.as_str()));
    if has("week") || token(&["wk", "weekly"]) {
        Some(WEEK_HOURS)
    } else if has("month") || token(&["mo"]) {
        Some(720.0)
    } else if has("session") || token(&["5h"]) {
        Some(REFERENCE_HOURS)
    } else {
        None
    }
}

/// What a window of this length holds, in the capacity's units.
fn capacity_for_hours(cap: &Capacity, hours: f32) -> f32 {
    if hours <= REFERENCE_HOURS {
        cap.reference
    } else if hours >= WEEK_HOURS {
        cap.week * hours / WEEK_HOURS
    } else {
        cap.reference + (cap.week - cap.reference) * (hours - REFERENCE_HOURS) / (WEEK_HOURS - REFERENCE_HOURS)
    }
}

/// `cost` (a share of `provider`'s 5-hour window) as a share of the window
/// labelled `label` with `scope`. A window of unknown length is charged as a
/// 5-hour one.
pub(crate) fn window_share(provider: Provider, cost: f32, label: &str, scope: &UsageWindowScope) -> f32 {
    let cap = capacity(provider);
    let held = window_hours(label).map_or(cap.reference, |hours| capacity_for_hours(cap, hours));
    let allowance = match scope {
        UsageWindowScope::ModelFamily(family) => cap
            .family_allowances
            .iter()
            .find(|(name, _)| tokens(family).any(|t| t == *name))
            .map_or(1.0, |(_, share)| *share),
        UsageWindowScope::AccountWide => 1.0,
    };
    cost * cap.reference / (held * allowance)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-6 * b.abs().max(1.0)
    }

    #[test]
    fn every_kind_and_provider_has_a_row() {
        for kind in [
            TurnKind::Worker,
            TurnKind::Lead,
            TurnKind::Coordinator,
            TurnKind::Manager,
            TurnKind::Reviewer,
            TurnKind::Verifier,
            TurnKind::UserMessage,
            TurnKind::Steer,
            TurnKind::Optional,
        ] {
            assert!(kind_usd(kind) > 0.0, "{kind:?}");
        }
        for provider in Provider::ALL {
            let cap = capacity(provider);
            assert!(cap.reference > 0.0 && cap.week > cap.reference, "{provider:?}");
        }
    }

    #[test]
    fn model_factor_matches_whole_tokens_and_falls_back_per_provider() {
        assert_eq!(model_factor(Provider::ClaudeCode, Some("claude-fable-5-1")), 7.6);
        assert_eq!(model_factor(Provider::ClaudeCode, Some("claude-opus-5-5")), 2.0);
        assert_eq!(model_factor(Provider::ClaudeCode, Some("claude-haiku-5-5")), 0.074);
        assert_eq!(model_factor(Provider::ClaudeCode, None), 2.0);
        assert_eq!(model_factor(Provider::ClaudeCode, Some("something-else")), 2.0);
        assert_eq!(model_factor(Provider::Codex, Some("gpt-6.1-terra")), 0.5);
        assert_eq!(model_factor(Provider::Codex, Some("gpt-6.2-sol")), 1.0);
        assert_eq!(model_factor(Provider::Codex, Some("solar")), 1.0, "only whole tokens match");
        assert_eq!(model_factor(Provider::Codex, None), 1.0);
        assert_eq!(model_factor(Provider::Antigravity, Some("gemini-4-neon")), 1.0);
    }

    #[test]
    fn a_turn_is_sized_for_each_window_from_its_capacity() {
        let week = UsageWindowScope::AccountWide;
        let fable = UsageWindowScope::ModelFamily("Fable".into());
        // A Sonnet worker turn on Claude: 0.54 of 5,320 a week.
        let sonnet = turn_cost(Provider::ClaudeCode, TurnKind::Worker, Some("claude-sonnet-5-5"));
        assert!(close(window_share(Provider::ClaudeCode, sonnet, "Week", &week), 0.54 / 5320.0));
        // A Fable worker turn: 7.6x that on the week, twice again on Fable's half.
        let f = turn_cost(Provider::ClaudeCode, TurnKind::Worker, Some("claude-fable-5-1"));
        let f_week = window_share(Provider::ClaudeCode, f, "Week", &week);
        assert!(close(f_week, 0.54 * 7.6 / 5320.0));
        assert!(close(window_share(Provider::ClaudeCode, f, "Fable Week", &fable), 2.0 * f_week));
        // Another family's weekly window has no allowance: charged as the week.
        let opus = UsageWindowScope::ModelFamily("Opus".into());
        assert!(close(window_share(Provider::ClaudeCode, f, "Opus Week", &opus), f_week));
        // Codex: a Sol worker turn is 0.54 of 6.9 per 5 hours and of 50 a week.
        let codex = turn_cost(Provider::Codex, TurnKind::Worker, Some("gpt-6.2-sol"));
        assert!(close(window_share(Provider::Codex, codex, "Session", &week), 0.54 / 6.9));
        assert!(close(window_share(Provider::Codex, codex, "Week", &week), 0.54 / 50.0));
        // Unknown length: the 5-hour share, unchanged.
        assert_eq!(window_share(Provider::Codex, codex, "", &week), codex);
        assert!(close(window_share(Provider::Antigravity, 0.02, "Gemini group", &week), 0.02));
        // Antigravity keeps the old 2% of 5 hours and 0.2% of a week for a worker turn.
        let agy = turn_cost(Provider::Antigravity, TurnKind::Worker, None);
        assert!(close(agy, 0.02));
        let agy_week = window_share(Provider::Antigravity, agy, "Gemini Models · Week", &week);
        assert!(close(agy_week, 0.002));
        // A month is 720/168 weeks.
        assert!(close(window_share(Provider::Codex, codex, "Month", &week), 0.54 / (50.0 * 720.0 / 168.0)));
    }

    #[test]
    fn window_hours_reads_the_label() {
        assert_eq!(window_hours("Session"), Some(5.0));
        assert_eq!(window_hours("5h"), Some(5.0));
        assert_eq!(window_hours("Gemini Models · 5h"), Some(5.0));
        assert_eq!(window_hours("Week"), Some(168.0));
        assert_eq!(window_hours("Fable Week"), Some(168.0));
        assert_eq!(window_hours("wk"), Some(168.0));
        assert_eq!(window_hours("Month"), Some(720.0));
        assert_eq!(window_hours(""), None);
        assert_eq!(window_hours("Gemini group"), None);
    }
}
