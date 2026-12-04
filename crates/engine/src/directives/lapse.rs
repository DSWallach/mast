//! The directive lapse reconcile driver (T15, R9/R13): the device that hosts
//! a Space runs [`mast_doc::RegistryDoc::reconcile_directive_lapses`] for it
//! when a row in force lacks a `lapseBasis` (rows written before T15 or by an
//! older peer) or a default-basis row's date drifted from anchor plus the
//! resolved lifetime (a peer's write, a lifetime set on another device). The
//! pass is level-triggered and idempotent; the decision is a read, so a
//! settled Space never takes the write path and never wakes the card loop.

use crate::WorkspaceHost;

/// Reconcile `space_id`'s lapses when this device hosts it and something
/// needs writing. Blocking. Returns the doc's report when a write ran.
pub fn run_space(
    workspace: &WorkspaceHost,
    space_id: &str,
    host_device_id: &str,
    now_ms: i64,
) -> Option<mast_doc::LapseReconcile> {
    if host_device_id != workspace.device_id() {
        return None;
    }
    match workspace.directive_lapse_reconcile_preview(space_id, now_ms) {
        Ok(preview) if !preview.wrote() => return None,
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(space = %space_id, error = %error.to_wire_message(), "directive lapse reconcile failed");
            return None;
        }
    }
    match workspace.mutate_registry(|doc| doc.reconcile_directive_lapses(space_id, now_ms)) {
        Ok(report) => {
            tracing::info!(
                space = %space_id,
                based = report.based.len(),
                restamped = report.restamped.len(),
                "directive lapses reconciled"
            );
            Some(report)
        }
        Err(error) => {
            tracing::warn!(space = %space_id, error = %error.to_wire_message(), "directive lapse reconcile failed");
            None
        }
    }
}
