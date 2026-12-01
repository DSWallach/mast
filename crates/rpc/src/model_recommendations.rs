//! Wire types of `GetModelRecommendations`: what the model-fit ledger suggests
//! for each launch role. Every type tolerates keys, roles and states a newer peer
//! adds, so an older build still decodes the reply.

use mast_proto::{LaunchRole, ReasoningLevel, StandingRoleModel};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRecommendationsParams {
    pub space_id: String,
    /// The item whose project and effective settings the answer is for. Absent:
    /// the Space-wide scope against the Space defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    /// Only these roles. Absent: every role that can be advised.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roles: Option<Vec<LaunchRole>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    Low,
    Medium,
    High,
}

/// A candidate that was not chosen, with only what the UI needs to compare it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunnerUp {
    pub model: StandingRoleModel,
    pub n: u32,
    pub lower_bound: f64,
    pub upper_bound: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RecommendationState {
    /// Fewer than `need` usable runs for every candidate; `have` is the most any has.
    Collecting { have: u32, need: u32 },
    /// Nothing to change: the suggestion equals the setting, or was dismissed.
    None,
    /// Only the fields that differ from the effective setting are present.
    #[serde(rename_all = "camelCase")]
    Suggested {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<StandingRoleModel>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<ReasoningLevel>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<u64>,
        confidence: Confidence,
        fingerprint: String,
        why: String,
        #[serde(default)]
        runner_ups: Vec<RunnerUp>,
    },
    #[serde(other)]
    Unknown,
}

fn unknown_role() -> LaunchRole {
    LaunchRole::Unknown
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoleRecommendation {
    /// A missing or unrecognised role reads as `Unknown`, so a newer peer's
    /// reply never fails to decode.
    #[serde(default = "unknown_role")]
    pub role: LaunchRole,
    /// The project had too little data, so the Space-wide runs were used.
    #[serde(default)]
    pub from_all_projects: bool,
    pub state: RecommendationState,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRecommendationsReply {
    #[serde(default)]
    pub recommendations: Vec<RoleRecommendation>,
    #[serde(default)]
    pub ledger_available: bool,
    /// When the newest run counted was observed, in unix milliseconds.
    #[serde(default)]
    pub data_as_of: Option<i64>,
    /// When the price list was last fetched, in unix milliseconds.
    #[serde(default)]
    pub prices_synced_at: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn get_model_recommendations_roles_filter_round_trips() {
        let params = ModelRecommendationsParams {
            space_id: "s".into(),
            item_id: Some("i".into()),
            roles: Some(vec![LaunchRole::Reviewer]),
        };
        let wire = serde_json::to_value(&params).unwrap();
        assert_eq!(
            wire,
            json!({"spaceId": "s", "itemId": "i", "roles": ["reviewer"]})
        );
        assert_eq!(
            serde_json::from_value::<ModelRecommendationsParams>(wire).unwrap(),
            params
        );
    }

    #[test]
    fn get_model_recommendations_missing_optionals_round_trip() {
        let params: ModelRecommendationsParams =
            serde_json::from_value(json!({"spaceId": "s"})).unwrap();
        assert_eq!(
            (params.item_id.as_ref(), params.roles.as_ref()),
            (None, None)
        );
        assert_eq!(
            serde_json::to_value(&params).unwrap(),
            json!({"spaceId": "s"})
        );
    }

    #[test]
    fn get_model_recommendations_reply_decodes_unknown_roles_and_extra_fields() {
        let reply: ModelRecommendationsReply = serde_json::from_value(json!({
            "recommendations": [
                {"role": "worker", "extra": 1,
                 "state": {"kind": "suggested", "window": 200000, "confidence": "high",
                           "fingerprint": "f", "why": "w", "future": true}},
                {"role": "pilot", "state": {"kind": "teleport"}},
            ],
            "ledgerAvailable": true, "dataAsOf": 5, "pricesSyncedAt": null, "later": [1],
        }))
        .unwrap();
        assert_eq!(reply.recommendations.len(), 2);
        assert_eq!(reply.recommendations[1].role, LaunchRole::Unknown);
        assert_eq!(reply.recommendations[1].state, RecommendationState::Unknown);
        let RecommendationState::Suggested {
            window, confidence, ..
        } = &reply.recommendations[0].state
        else {
            panic!("worker suggestion lost");
        };
        assert_eq!((*window, *confidence), (Some(200_000), Confidence::High));
        assert!(reply.ledger_available && reply.data_as_of == Some(5));
    }
}
