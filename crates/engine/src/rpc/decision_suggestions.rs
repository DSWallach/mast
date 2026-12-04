//! Decision-model suggestions (T6, `docs/internal/decision-suggestions.md`):
//! the settings and the dismiss RPCs. User only (control surface) and
//! device-addressable: the TypeSafe key, the settings and the log are this
//! device's. Boxed so `handle`'s future stays small (the STACK RULE on
//! `EngineRpc::handle`).

use super::*;
use mast_proto::decision_suggestions::{
    DecisionSuggestionSettings, DismissUnrecordedDecisionParams, DismissUnrecordedDecisionReply,
};

impl EngineRpc {
    pub(super) fn decision_suggestion_rpc<'a>(
        &'a self,
        method: &'a str,
        params: serde_json::Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<RpcReply, RpcError>> + Send + 'a>> {
        Box::pin(async move {
            let suggestions = crate::decision_suggestions::shared(&self.workspace.store_root());
            let blocking = |e: tokio::task::JoinError| RpcError::Failed(e.to_string());
            match method {
                methods::GET_DECISION_SUGGESTION_SETTINGS => {
                    let status = tokio::task::spawn_blocking(move || suggestions.status()).await.map_err(blocking)?;
                    RpcReply::value(&status)
                }
                methods::SET_DECISION_SUGGESTION_SETTINGS => {
                    let p: DecisionSuggestionSettings = parse_params(params)?;
                    let status = tokio::task::spawn_blocking(move || suggestions.set_settings(p))
                        .await
                        .map_err(blocking)?
                        .map_err(RpcError::Failed)?;
                    RpcReply::value(&status)
                }
                methods::DISMISS_UNRECORDED_DECISION => {
                    let p: DismissUnrecordedDecisionParams = parse_params(params)?;
                    let now = chrono::Utc::now().timestamp_millis();
                    let removed =
                        tokio::task::spawn_blocking(move || suggestions.dismiss(&p.id, now)).await.map_err(blocking)?;
                    RpcReply::value(&DismissUnrecordedDecisionReply { removed })
                }
                other => Err(RpcError::Failed(format!("{other} is not a decision suggestion method"))),
            }
        })
    }
}
