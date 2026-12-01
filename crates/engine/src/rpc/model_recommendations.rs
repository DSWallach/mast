//! `GetModelRecommendations`: the model-fit ledger's advice for each launch role,
//! for one item's project and effective settings.

use super::*;
use crate::model_fit::{Effective, Inputs, ModelKey, recommend};
use mast_proto::{ExplicitChoice, LaunchRole, WorkOutlineSnapshot, layers_for, resolve_layers};
use mast_rpc::model_recommendations::{ModelRecommendationsParams, ModelRecommendationsReply};

/// The project `item_id` sits in, itself if it is one. A bound keeps a bad
/// snapshot from looping.
fn project_of(snapshot: &WorkOutlineSnapshot, item_id: &str) -> Option<String> {
    let mut next = Some(item_id.to_owned());
    for _ in 0..256 {
        let item = snapshot.item(&next.take()?)?;
        if item.is_project {
            return Some(item.id.clone());
        }
        next = item.parent_work_item_id.clone();
    }
    None
}

fn effective(snapshot: &WorkOutlineSnapshot, item_id: &str, role: LaunchRole) -> Effective {
    // An unknown item leaves only the Space layer, so no item is the Space defaults.
    let layers = layers_for(snapshot, item_id, role);
    let resolved = resolve_layers(&layers, &ExplicitChoice::default());
    Effective {
        model: resolved
            .model
            .value
            .and_then(|model| Some(ModelKey::new(model.harness, model.model?))),
        effort: resolved.effort.value,
        window: resolved.context_window.value,
        dismissed: layers
            .iter()
            .find_map(|layer| layer.setting.dismissed.clone()),
    }
}

pub(super) fn compute(
    store_root: &std::path::Path,
    snapshot: &WorkOutlineSnapshot,
    params: &ModelRecommendationsParams,
    prices_synced_at: Option<i64>,
) -> Result<ModelRecommendationsReply, RpcError> {
    let stats = crate::model_fit::read_model_stats(store_root)
        .map_err(|e| RpcError::Failed(e.to_string()))?;
    let item_id = params
        .item_id
        .as_deref()
        .filter(|id| snapshot.item(id).is_some())
        .unwrap_or_default();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64);
    let project = project_of(snapshot, item_id);
    let inputs = Inputs {
        now_ms,
        space_id: Some(params.space_id.as_str()),
        project_id: project.as_deref(),
        project_of: &|work_item| project_of(snapshot, work_item),
        effective: &|role| effective(snapshot, item_id, role),
        offered_windows: &|_| Vec::new(),
    };
    let found = recommend(&stats, &inputs, params.roles.as_deref());
    Ok(ModelRecommendationsReply {
        recommendations: found.items,
        ledger_available: stats.ledger_available,
        data_as_of: found.data_as_of,
        prices_synced_at,
    })
}
