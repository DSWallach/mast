//! The ledger-v2 migration driver (T5, D-98): the device that hosts a Space
//! runs [`mast_doc::RegistryDoc::migrate_directive_ledger`] for it once its
//! first-model rows in force or pending need rewriting. The pass is
//! level-triggered and idempotent (a second run writes nothing), so the
//! directive card loop calls it before every reconcile; while a paired device
//! lacks `directive-ledger-v2` it writes nothing and is tried again later.
//! The decision is a read ([`WorkspaceHost::directive_ledger_migration_preview`]):
//! only a pass that will write takes the write path, so a closed gate never
//! wakes the loop.

use mast_proto::directives::{DirectiveKind, DirectiveStatus, DirectiveView};

use crate::WorkspaceHost;

/// Whether a view is a first-model row the migration would rewrite.
fn needs_migration(view: &DirectiveView) -> bool {
    view.ledger_version < mast_proto::directives::LEDGER_VERSION_2
        && view.kind != DirectiveKind::Unknown
        && matches!(view.status, DirectiveStatus::Active | DirectiveStatus::Proposed)
}

/// Migrate `space_id` when this device hosts it and it holds rows to
/// rewrite. Blocking. Returns the doc's report when the pass ran.
pub fn run_space(
    workspace: &WorkspaceHost,
    space_id: &str,
    host_device_id: &str,
    now_ms: i64,
) -> Option<mast_doc::LedgerMigration> {
    if host_device_id != workspace.device_id() {
        return None;
    }
    // The shared resolve: the card reconcile reads the same views next.
    if !workspace.directive_views_shared(space_id, now_ms).iter().any(needs_migration) {
        return None;
    }
    // Decide with a read: a closed gate, or rows the safety net keeps on v1,
    // must not take the write path, whose change notification would wake
    // this loop again.
    match workspace.directive_ledger_migration_preview(space_id, now_ms) {
        Ok(preview) if !preview.wrote() => {
            if !preview.blocked_by.is_empty() {
                tracing::debug!(space = %space_id, blocked_by = ?preview.blocked_by, "directive ledger migration waits for peers");
            }
            return Some(preview);
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(space = %space_id, error = %error.to_wire_message(), "directive ledger migration failed");
            return None;
        }
    }
    match workspace.mutate_registry(|doc| doc.migrate_directive_ledger(space_id, now_ms)) {
        Ok(report) => {
            if report.wrote() {
                tracing::info!(
                    space = %space_id,
                    migrated = report.migrated.len(),
                    choices = report.choices.len(),
                    "directive ledger migrated to v2"
                );
                if !report.oversized_sets.is_empty() {
                    tracing::warn!(
                        space = %space_id,
                        sets = ?report.oversized_sets,
                        max = mast_proto::directives::limits::MAX_REVISION_ENTRIES,
                        "directive ledger migration recorded no revision for sets over the entry cap"
                    );
                }
            } else if !report.blocked_by.is_empty() {
                tracing::debug!(space = %space_id, blocked_by = ?report.blocked_by, "directive ledger migration waits for peers");
            }
            Some(report)
        }
        Err(error) => {
            tracing::warn!(space = %space_id, error = %error.to_wire_message(), "directive ledger migration failed");
            None
        }
    }
}
