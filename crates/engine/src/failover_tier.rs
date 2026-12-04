//! The model a quota failover launches on another provider.
//!
//! Balanced failover may move a worker launch to another provider. The model
//! the caller asked for keeps its tier there: small stays small, mid stays mid
//! and top stays top, by the ladder in [`failover_tier`]. Within the tier the cost factors in
//! [`crate::quota_costs`] choose the model closest in cost without costing
//! more, or, when every model of the tier costs more, the cheapest of them.
//! The reasoning level is kept or moved to the nearest one at or below it the
//! new model lists (above only when none is lower). The context window is kept
//! or clamped to the largest supported size at or below the requested size. A request with no model takes the tier of its harness's default:
//! the built-in one, else the first model in that harness's catalog (Codex
//! lists its default first). A model off the ladders (or none) has no equivalent: the caller then
//! stays on its own provider or is refused, never launched on the new
//! provider's default model.

use mast_proto::{HarnessId, Model, ModelTier, ReasoningLevel};

use crate::model_defaults::{CONTEXT_WINDOW_OPTION, offered_windows};

/// What a failover launches on the new provider.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Equivalent {
    /// The requested model the tier came from (the default when none was named).
    pub source: String,
    pub model: String,
    pub reasoning: Option<ReasoningLevel>,
    /// A supported context window in the new model's spelling.
    pub context_window: Option<String>,
    /// What was adjusted, for the launch note (empty when nothing was).
    pub notes: Vec<String>,
}

/// Why a failover has nothing to launch on the new provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NoEquivalent {
    /// The request named no model, so there is no tier to keep.
    NoModel,
    /// The requested model is off the known ladders.
    UnknownTier(String),
    /// The new provider's catalog lists no model of the tier.
    NoModelOfTier { model: String, tier: ModelTier },
}

impl NoEquivalent {
    pub(crate) fn describe(&self, to: HarnessId) -> String {
        match self {
            Self::NoModel => format!(
                "the request names no model and its harness lists no default, so there is no tier to keep on {}",
                harness_name(to)
            ),
            Self::UnknownTier(model) => format!(
                "{model} has no known tier, so no equivalent on {} can be chosen",
                harness_name(to)
            ),
            Self::NoModelOfTier { model, tier } => format!(
                "{} lists no {} model to match {model}",
                harness_name(to),
                tier_name(*tier)
            ),
        }
    }
}

/// A harness's provider name (Claude Code, Codex), as quota notes spell it.
pub(crate) fn harness_name(harness: HarnessId) -> String {
    crate::quota_probes::provider_of(harness)
        .map_or_else(|| format!("{harness:?}"), |p| p.display().to_owned())
}

pub(crate) fn tier_name(tier: ModelTier) -> &'static str {
    match tier {
        ModelTier::Small => "small",
        ModelTier::Medium => "mid-tier",
        ModelTier::Large => "top-tier",
    }
}

/// The failover ladder: the tier a model keeps when failover moves it to
/// another provider. It is [`crate::model_fit::known_tier`] except on Codex,
/// where Sol sits with Astra at the top (it is priced and used as a frontier
/// model) and Terra alone is mid-tier. Antigravity's Neon and Carbon are
/// mid- and top-tier respectively. Model fit and quota costs keep their own ladder.
pub(crate) fn failover_tier(harness: HarnessId, model: &str) -> Option<ModelTier> {
    match harness {
        HarnessId::Codex if model.ends_with("-luna") => Some(ModelTier::Small),
        HarnessId::Codex if model.ends_with("-terra") => Some(ModelTier::Medium),
        HarnessId::Codex if model.ends_with("-sol") || model.ends_with("-astra") => Some(ModelTier::Large),
        HarnessId::Codex => None,
        HarnessId::Antigravity => match model {
            "gemini-4-neon" => Some(ModelTier::Medium),
            "gemini-4-carbon" => Some(ModelTier::Large),
            _ => None,
        },
        _ => crate::model_fit::known_tier(harness, model),
    }
}

/// The model on `to` (from its `catalog`) of the same tier as `model` on
/// `from`, with the reasoning level and context window carried over. With no
/// `model`, the tier is that of `from`'s default: its built-in one, else the
/// first model `from_catalog` lists.
#[allow(clippy::too_many_arguments)]
pub(crate) fn equivalent(
    from: HarnessId,
    from_catalog: &[Model],
    model: Option<&str>,
    reasoning: Option<ReasoningLevel>,
    context_window: Option<&str>,
    to: HarnessId,
    catalog: &[Model],
) -> Result<Equivalent, NoEquivalent> {
    // No model named: the requested harness's default is what it would have
    // run, so its tier is the one to keep.
    let model = mast_proto::resolve_model(from, model)
        .or_else(|| from_catalog.first().map(|m| m.id.clone()))
        .ok_or(NoEquivalent::NoModel)?;
    let model = model.as_str();
    let tier = failover_tier(from, model)
        .ok_or_else(|| NoEquivalent::UnknownTier(model.to_owned()))?;
    let factor = |harness, id: &str| {
        crate::quota_probes::provider_of(harness)
            .and_then(|provider| crate::quota_costs::known_model_factor(provider, id))
    };
    let asked = factor(from, model);
    let candidates: Vec<(&Model, Option<f32>)> = catalog
        .iter()
        .filter(|m| failover_tier(to, &m.id) == Some(tier))
        .map(|m| (m, factor(to, &m.id)))
        .collect();
    let chosen = pick(&candidates, asked).ok_or_else(|| NoEquivalent::NoModelOfTier {
        model: model.to_owned(),
        tier,
    })?;
    let mut notes = Vec::new();
    let reasoning = reasoning.and_then(|level| {
        let kept = nearest_level(level, &chosen.reasoning_levels);
        match kept {
            Some(near) if near != level => notes.push(format!(
                "reasoning {} is not offered by {}, so {} ({})",
                level_name(level),
                chosen.id,
                level_name(near),
                if near < level { "the nearest below" } else { "nothing lower is offered" }
            )),
            None => notes.push(format!(
                "{} lists no reasoning levels, so reasoning {} is dropped",
                chosen.id,
                level_name(level)
            )),
            Some(_) => {}
        }
        kept
    });
    let context_window = context_window.and_then(|window| {
        let tokens = mast_proto::parse_context_window_tokens(window);
        let offered = offered_windows(catalog, Some(&chosen.id));
        let kept = tokens.and_then(|tokens| {
            offered.iter().rev().find(|(size, _)| *size <= tokens)
        });
        match kept {
            Some((size, id)) => {
                if Some(*size) != tokens {
                    notes.push(format!("context window {window} was clamped to {id} on {}", chosen.id));
                }
                Some(id.clone())
            }
            None => {
                notes.push(format!(
                    "context window {window} is not offered by {}, so its default applies",
                    chosen.id
                ));
                None
            }
        }
    });
    Ok(Equivalent { source: model.to_owned(), model: chosen.id.clone(), reasoning, context_window, notes })
}

/// Among same-tier candidates: the one closest in cost that costs no more
/// than the request, else the cheapest. A candidate with no known factor is
/// taken only when no candidate has one. Ties keep catalog order.
fn pick<'a>(candidates: &[(&'a Model, Option<f32>)], asked: Option<f32>) -> Option<&'a Model> {
    let priced: Vec<(&Model, f32)> =
        candidates.iter().filter_map(|(m, f)| f.map(|f| (*m, f))).collect();
    if priced.is_empty() {
        return candidates.first().map(|(m, _)| *m);
    }
    let first_max = |items: &mut dyn Iterator<Item = (&'a Model, f32)>| {
        items.fold(None::<(&'a Model, f32)>, |best, (m, f)| match best {
            Some((_, b)) if b >= f => best,
            _ => Some((m, f)),
        })
    };
    let first_min = |items: &mut dyn Iterator<Item = (&'a Model, f32)>| {
        items.fold(None::<(&'a Model, f32)>, |best, (m, f)| match best {
            Some((_, b)) if b <= f => best,
            _ => Some((m, f)),
        })
    };
    let within = asked.and_then(|asked| {
        first_max(&mut priced.iter().copied().filter(|(_, f)| *f <= asked + f32::EPSILON))
    });
    within.or_else(|| first_min(&mut priced.iter().copied())).map(|(m, _)| m)
}

/// `level` if `offered` lists it, else the highest listed level below it, so
/// a failover never raises the reasoning (and its cost) on its own; the
/// lowest listed level above it only when none is lower. `None` when nothing
/// is listed.
fn nearest_level(level: ReasoningLevel, offered: &[ReasoningLevel]) -> Option<ReasoningLevel> {
    let below = offered.iter().copied().filter(|l| *l <= level).max();
    below.or_else(|| offered.iter().copied().min())
}

pub(crate) fn level_name(level: ReasoningLevel) -> String {
    serde_json::to_value(level)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{level:?}"))
}

/// The requested context window, from a config's model options.
pub(crate) fn requested_window(options: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    match options.get(CONTEXT_WINDOW_OPTION)? {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mast_proto::{ModelOption, ModelOptionChoice};
    use ReasoningLevel::{High, Low, Medium, Minimal, XHigh};

    fn model(id: &str, levels: &[ReasoningLevel], windows: &[&str]) -> Model {
        let options = if windows.is_empty() {
            Vec::new()
        } else {
            vec![ModelOption {
                id: CONTEXT_WINDOW_OPTION.into(),
                label: "Context Window".into(),
                choices: windows
                    .iter()
                    .map(|w| ModelOptionChoice { id: (*w).into(), label: (*w).into() })
                    .collect(),
                default_choice: windows[0].into(),
            }]
        };
        Model { id: id.into(), label: id.into(), description: None, reasoning_levels: levels.to_vec(), options }
    }

    fn codex() -> Vec<Model> {
        vec![
            model("gpt-6.2-sol", &[Low, Medium, High, XHigh], &["272000", "200000"]),
            model("gpt-6.1-terra", &[Low, Medium, High], &["128000"]),
            model("gpt-6.1-luna", &[Minimal, Medium, High], &["200000"]),
            model("gpt-6-astra", &[High, XHigh], &[]),
        ]
    }

    fn claude() -> Vec<Model> {
        vec![
            model("claude-fable-5-2", &[Low, Medium, High, XHigh], &["200k", "1m"]),
            model("claude-opus-5-5", &[Low, Medium, High, XHigh], &["200k", "1m"]),
            model("claude-sonnet-5-5", &[Low, Medium, High], &["200k", "1m"]),
            model("claude-haiku-5-5", &[Low, Medium], &["200k"]),
        ]
    }

    #[test]
    fn a_small_low_request_keeps_the_small_tier_and_the_nearest_reasoning() {
        let got = equivalent(HarnessId::ClaudeCode, &[], Some("claude-haiku-5-5"), Some(Low), Some("200k"), HarnessId::Codex, &codex()).unwrap();
        assert_eq!(got.model, "gpt-6.1-luna");
        // Luna lists minimal and medium around low: the lower one on a tie.
        assert_eq!(got.reasoning, Some(Minimal));
        assert_eq!(got.context_window.as_deref(), Some("200000"));
        assert!(got.notes.iter().any(|n| n.contains("reasoning low") && n.contains("minimal")), "{:?}", got.notes);
    }

    #[test]
    fn a_mid_request_keeps_the_mid_tier_and_its_reasoning() {
        let got = equivalent(HarnessId::ClaudeCode, &[], Some("claude-sonnet-5-5"), Some(Medium), Some("200k"), HarnessId::Codex, &codex()).unwrap();
        // On the failover ladder Terra alone is mid-tier on Codex.
        assert_eq!((got.model.as_str(), got.reasoning), ("gpt-6.1-terra", Some(Medium)));
        assert_eq!(got.context_window.as_deref(), Some("128000"));
        assert!(got.notes.iter().any(|n| n.contains("clamped to 128000")));
        let back = equivalent(HarnessId::Codex, &[], Some("gpt-6.1-terra"), Some(High), None, HarnessId::ClaudeCode, &claude()).unwrap();
        assert_eq!((back.model.as_str(), back.reasoning), ("claude-sonnet-5-5", Some(High)));
    }

    #[test]
    fn a_top_request_keeps_the_top_tier() {
        let got = equivalent(HarnessId::ClaudeCode, &[], Some("claude-opus-5-5"), Some(High), Some("1m"), HarnessId::Codex, &codex()).unwrap();
        // Sol and Astra are top-tier; Sol is the one closest in cost without costing more.
        assert_eq!((got.model.as_str(), got.reasoning), ("gpt-6.2-sol", Some(High)));
        assert_eq!(got.context_window.as_deref(), Some("272000"));
        assert!(got.notes.iter().any(|n| n.contains("context window 1m")), "{:?}", got.notes);
        // Astra maps back to the top-tier model that costs no more: Opus, not Fable.
        let back = equivalent(HarnessId::Codex, &[], Some("gpt-6-astra"), Some(XHigh), None, HarnessId::ClaudeCode, &claude()).unwrap();
        assert_eq!((back.model.as_str(), back.reasoning), ("claude-opus-5-5", Some(XHigh)));
        let fable = equivalent(HarnessId::ClaudeCode, &[], Some("claude-fable-5-2"), Some(High), None, HarnessId::Codex, &codex()).unwrap();
        assert_eq!((fable.model.as_str(), fable.reasoning), ("gpt-6-astra", Some(High)));
        let sol = equivalent(HarnessId::Codex, &[], Some("gpt-6.2-sol"), Some(High), None, HarnessId::ClaudeCode, &claude()).unwrap();
        assert_eq!((sol.model.as_str(), sol.reasoning), ("claude-opus-5-5", Some(High)));
    }

    #[test]
    fn antigravity_keeps_sonnet_and_opus_in_their_tiers() {
        let catalog = [
            model("gemini-4-neon", &[Medium], &[]),
            model("gemini-4-carbon", &[Medium], &[]),
        ];
        for (source, target) in [
            ("claude-sonnet-5-5", "gemini-4-neon"),
            ("claude-opus-5-5", "gemini-4-carbon"),
        ] {
            let got = equivalent(HarnessId::ClaudeCode, &[], Some(source), Some(Medium), None,
                HarnessId::Antigravity, &catalog).unwrap();
            assert_eq!((got.model.as_str(), got.reasoning), (target, Some(Medium)));
        }
    }

    #[test]
    fn the_failover_ladder_puts_sol_at_the_top_and_terra_in_the_middle() {
        assert_eq!(failover_tier(HarnessId::Codex, "gpt-6.1-luna"), Some(ModelTier::Small));
        assert_eq!(failover_tier(HarnessId::Codex, "gpt-6.1-terra"), Some(ModelTier::Medium));
        assert_eq!(failover_tier(HarnessId::Codex, "gpt-6.2-sol"), Some(ModelTier::Large));
        assert_eq!(failover_tier(HarnessId::Codex, "gpt-6-astra"), Some(ModelTier::Large));
        assert_eq!(failover_tier(HarnessId::ClaudeCode, "claude-sonnet-5-5"), Some(ModelTier::Medium));
        assert_eq!(failover_tier(HarnessId::Codex, "custom"), None);
    }

    #[test]
    fn a_request_with_no_model_keeps_the_tier_of_its_harness_default() {
        // Codex has no built-in default; its catalog lists the default first.
        let got = equivalent(HarnessId::Codex, &codex(), None, Some(Medium), None, HarnessId::ClaudeCode, &claude()).unwrap();
        assert_eq!((got.source.as_str(), got.model.as_str()), ("gpt-6.2-sol", "claude-opus-5-5"));
        let luna_first: Vec<Model> = codex().into_iter().rev().filter(|m| !m.id.ends_with("-astra")).collect();
        assert_eq!(luna_first[0].id, "gpt-6.1-luna");
        let small = equivalent(HarnessId::Codex, &luna_first, None, None, None, HarnessId::ClaudeCode, &claude()).unwrap();
        assert_eq!(small.model, "claude-haiku-5-5");
        // Claude Code's built-in default wins over its catalog order.
        let built_in = equivalent(HarnessId::ClaudeCode, &claude(), None, None, None, HarnessId::Codex, &codex()).unwrap();
        assert_eq!(built_in.source, HarnessId::ClaudeCode.default_model().unwrap());
        // No built-in default and an empty catalog: nothing to keep.
        assert_eq!(
            equivalent(HarnessId::Codex, &[], None, None, None, HarnessId::ClaudeCode, &claude()),
            Err(NoEquivalent::NoModel)
        );
    }

    #[test]
    fn reasoning_moves_down_before_it_moves_up() {
        // High on a model listing low and xhigh: low (below), though xhigh is closer.
        let catalog = vec![model("gpt-6.1-terra", &[Low, XHigh], &[])];
        let got = equivalent(HarnessId::ClaudeCode, &[], Some("claude-sonnet-5-5"), Some(High), None, HarnessId::Codex, &catalog).unwrap();
        assert_eq!(got.reasoning, Some(Low));
        assert!(got.notes.iter().any(|n| n.contains("so low (the nearest below)")), "{:?}", got.notes);
        // Nothing lower: the lowest level above, with a note.
        let catalog = vec![model("gpt-6-astra", &[High, XHigh], &[])];
        let got = equivalent(HarnessId::ClaudeCode, &[], Some("claude-fable-5-2"), Some(Low), None, HarnessId::Codex, &catalog).unwrap();
        assert_eq!(got.reasoning, Some(High));
        assert!(got.notes.iter().any(|n| n.contains("so high (nothing lower is offered)")), "{:?}", got.notes);
    }

    #[test]
    fn no_equivalent_is_an_error_never_a_default_model() {
        let small_only_missing: Vec<Model> = codex().into_iter().filter(|m| !m.id.ends_with("-luna")).collect();
        assert_eq!(
            equivalent(HarnessId::ClaudeCode, &[], Some("claude-haiku-5-5"), Some(Low), None, HarnessId::Codex, &small_only_missing),
            Err(NoEquivalent::NoModelOfTier { model: "claude-haiku-5-5".into(), tier: ModelTier::Small })
        );
        assert_eq!(
            equivalent(HarnessId::ClaudeCode, &[], Some("claude-haiku-5-5"), None, None, HarnessId::Antigravity, &[model("gemini-4-neon", &[], &[])]),
            Err(NoEquivalent::NoModelOfTier { model: "claude-haiku-5-5".into(), tier: ModelTier::Small })
        );
        // No model and no built-in default: nothing to keep, so no equivalent.
        assert!(matches!(
            equivalent(HarnessId::Antigravity, &[], None, None, None, HarnessId::Codex, &codex()),
            Err(NoEquivalent::NoModel | NoEquivalent::UnknownTier(_))
        ));
        assert_eq!(
            equivalent(HarnessId::ClaudeCode, &[], Some("custom-model"), None, None, HarnessId::Codex, &codex()),
            Err(NoEquivalent::UnknownTier("custom-model".into()))
        );
        assert_eq!(
            equivalent(HarnessId::ClaudeCode, &[], Some("claude-sonnet-5-5"), None, None, HarnessId::Codex, &[]),
            Err(NoEquivalent::NoModelOfTier { model: "claude-sonnet-5-5".into(), tier: ModelTier::Medium })
        );
    }

    #[test]
    fn a_model_with_no_levels_drops_the_reasoning_with_a_note() {
        let catalog = vec![model("gpt-6.1-luna", &[], &[])];
        let got = equivalent(HarnessId::ClaudeCode, &[], Some("claude-haiku-5-5"), Some(Low), None, HarnessId::Codex, &catalog).unwrap();
        assert_eq!((got.model.as_str(), got.reasoning), ("gpt-6.1-luna", None));
        assert!(got.notes.iter().any(|n| n.contains("lists no reasoning levels")), "{:?}", got.notes);
    }
}
