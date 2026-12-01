//! The directive ledger RPCs (capability `directive-ledger-v1`). Writes are
//! the local user's `WorkOutlineMutate` ops (so only the user reviews);
//! reads answer from the local registry replica. Boxed so `handle`'s future
//! stays small.

use super::*;
use mast_proto::directives::{
    CompareDirectiveSetsParams, GetDirectiveSetParams, ListDirectivesParams, ProposeDirectiveParams,
    RecordDirectiveCopyParams, ReviewDirectivesParams,
};

fn failed(error: mast_proto::WorkOutlineError) -> RpcError {
    RpcError::Failed(error.to_wire_message())
}

impl EngineRpc {
    pub(super) fn directive_rpc<'a>(
        &'a self,
        method: &'a str,
        params: serde_json::Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<RpcReply, RpcError>> + Send + 'a>> {
        Box::pin(async move {
            let now = chrono::Utc::now().timestamp_millis();
            let mutation = match method {
                methods::PROPOSE_DIRECTIVE => {
                    mast_proto::WorkOutlineMutation::ProposeDirective(Box::new(parse_params::<ProposeDirectiveParams>(params)?))
                }
                methods::REVIEW_DIRECTIVES => {
                    mast_proto::WorkOutlineMutation::ReviewDirectives(Box::new(parse_params::<ReviewDirectivesParams>(params)?))
                }
                methods::RECORD_DIRECTIVE_COPY => mast_proto::WorkOutlineMutation::RecordDirectiveCopy(Box::new(
                    parse_params::<RecordDirectiveCopyParams>(params)?,
                )),
                methods::LIST_DIRECTIVES => {
                    let p: ListDirectivesParams = parse_params(params)?;
                    return RpcReply::value(&crate::directives::ledger::list(&self.workspace, &p, now).map_err(failed)?);
                }
                methods::GET_DIRECTIVE_SET => {
                    let p: GetDirectiveSetParams = parse_params(params)?;
                    return RpcReply::value(&crate::directives::ledger::get_set(&self.workspace, &p, now).map_err(failed)?);
                }
                methods::COMPARE_DIRECTIVE_SETS => {
                    let p: CompareDirectiveSetsParams = parse_params(params)?;
                    return RpcReply::value(&crate::directives::diff::compare(&self.workspace, &p, now).map_err(failed)?);
                }
                other => return Err(RpcError::Failed(format!("{other} is not a directive method"))),
            };
            let service = self.work_outline.clone();
            let reply = tokio::task::spawn_blocking(move || service.mutate(&mutation))
                .await
                .map_err(|e| RpcError::Failed(e.to_string()))?
                .map_err(failed)?;
            RpcReply::value(&reply)
        })
    }
}
