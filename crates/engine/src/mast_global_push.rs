//! Pushes Mast-global instruction changes (D-85, D-97) to the chats this
//! device hosts: see [`DocHost::push_mast_global_revisions`]. Each device
//! runs the loop for its own chats, so an edit made on any device reaches
//! every running Mast chat once the `userInstructions` rows sync.

use std::time::Duration;

use crate::doc_host::DocHost;
use crate::workspace_host::WorkspaceHost;

/// Registry changes arrive in bursts (a sync frame, an import); one pass per
/// burst.
const DEBOUNCE: Duration = Duration::from_secs(2);

/// Run a pass at startup and after every registry change (debounced) until
/// `cancel` fires. A pass is a no-op unless the Mast-global list changed
/// since the last one that succeeded.
pub fn spawn(
    doc_host: DocHost,
    workspace: WorkspaceHost,
    cancel: tokio_util::sync::CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut changes = workspace.watch_changes();
        let mut last_key: Option<String> = None;
        loop {
            let host = doc_host.clone();
            let handle = tokio::task::spawn_blocking(move || {
                let pushed = host.push_mast_global_revisions(&mut last_key);
                (pushed, last_key)
            });
            match handle.await {
                Ok((pushed, key)) => {
                    last_key = key;
                    if !pushed.is_empty() {
                        tracing::debug!(chats = pushed.len(), "Mast-global instructions pushed");
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "Mast-global push panicked");
                    last_key = None;
                }
            }
            tokio::select! {
                _ = cancel.cancelled() => break,
                changed = changes.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = tokio::time::sleep(DEBOUNCE) => {}
                    }
                    let _ = changes.borrow_and_update();
                }
            }
        }
    })
}
