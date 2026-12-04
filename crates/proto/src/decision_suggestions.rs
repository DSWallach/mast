//! Decision-model suggestions (T6; D-95): the wire types of the three
//! TypeSafe suggestions and their settings.
//!
//! Every suggestion only suggests. Nothing here writes a placement, a
//! `supersedes` link or a directive: the user decides. Each feature is
//! `disabled`, `shadow` (asked and logged with its outcome, never shown) or
//! `suggest` (shown). With no TypeSafe key every feature is off, whatever is
//! set. See `docs/internal/decision-suggestions.md`.

use serde::{Deserialize, Serialize};

/// One feature's mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DecisionSuggestionMode {
    Disabled,
    /// Asked and logged with outcome records; never shown.
    Shadow,
    /// Shown as a suggestion.
    Suggest,
    #[serde(other)]
    Unknown,
}

impl DecisionSuggestionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Shadow => "shadow",
            Self::Suggest => "suggest",
            Self::Unknown => "unknown",
        }
    }
}

/// The three suggestions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DecisionSuggestionFeature {
    /// A placement for each clause Import Agents Files reads.
    ImportClassification,
    /// "May replace D-n" on a "Which holds?" pair.
    Supersession,
    /// A message of the user's in a Manager or coordinating chat that states
    /// a standing decision or focus no directive records.
    UnrecordedDecision,
}

impl DecisionSuggestionFeature {
    pub const ALL: [Self; 3] = [Self::ImportClassification, Self::Supersession, Self::UnrecordedDecision];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ImportClassification => "importClassification",
            Self::Supersession => "supersession",
            Self::UnrecordedDecision => "unrecordedDecision",
        }
    }
}

/// What the user set. An unset feature follows the default: `shadow` when a
/// TypeSafe key is configured, `disabled` otherwise.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DecisionSuggestionSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub import_classification: Option<DecisionSuggestionMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supersession: Option<DecisionSuggestionMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unrecorded_decision: Option<DecisionSuggestionMode>,
}

impl DecisionSuggestionSettings {
    pub fn get(&self, feature: DecisionSuggestionFeature) -> Option<DecisionSuggestionMode> {
        match feature {
            DecisionSuggestionFeature::ImportClassification => self.import_classification,
            DecisionSuggestionFeature::Supersession => self.supersession,
            DecisionSuggestionFeature::UnrecordedDecision => self.unrecorded_decision,
        }
    }
}

/// Whether the TypeSafe key is configured, and the line Settings shows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionSuggestionHealth {
    pub key_configured: bool,
    pub line: String,
}

/// `GetDecisionSuggestionSettings` `{}` and `SetDecisionSuggestionSettings`
/// (`DecisionSuggestionSettings`) reply.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionSuggestionStatus {
    /// As set (unset features absent).
    pub settings: DecisionSuggestionSettings,
    /// What each feature does now: the setting, the default, or `disabled`
    /// without a key.
    pub effective: DecisionSuggestionSettings,
    pub health: DecisionSuggestionHealth,
}

/// A message of the user's that may state a standing decision or focus no
/// directive records (`suggest` mode only). "Record as directive" is a
/// `ProposeDirective` citing `chatId`/`messageId`; once a directive cites the
/// message, the row is gone.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnrecordedDecision {
    /// `unrecorded:<hash>`, the id `DismissUnrecordedDecision` takes.
    pub id: String,
    pub chat_id: String,
    pub message_id: String,
    /// The message, clipped.
    pub quote: String,
    /// The model's probability, in percent.
    pub percent: u8,
    pub at_ms: i64,
    /// The work item of the chat's role (a Manager's or Lead's scope).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_item_id: Option<String>,
}

/// `DismissUnrecordedDecision` (RPC, user): drop one flagged message.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DismissUnrecordedDecisionParams {
    pub id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DismissUnrecordedDecisionReply {
    pub removed: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_and_unknown_modes_are_kept_readable() {
        let settings: DecisionSuggestionSettings =
            serde_json::from_str(r#"{"supersession":"suggest","importClassification":"later"}"#).unwrap();
        assert_eq!(settings.supersession, Some(DecisionSuggestionMode::Suggest));
        assert_eq!(settings.import_classification, Some(DecisionSuggestionMode::Unknown));
        assert_eq!(settings.unrecorded_decision, None);
        let json = serde_json::to_value(DecisionSuggestionSettings::default()).unwrap();
        assert_eq!(json, serde_json::json!({}));
    }
}
