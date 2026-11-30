//! The Documentation section of Work Item Details: a project's documentation
//! inventory, read (and scanned when none is recorded) from the project's
//! owner device by the action bar's "View documentation inventory". A child
//! module of `details_panel`, so it uses the surface's private state directly.
use gpui::{AnyElement, Context, prelude::*};
use mast_proto::{WorkItemView, WorkOutlineSnapshot};

use super::{DetailsEvent, WorkItemDetails};
use crate::components::{SummaryChip, SummaryTone};
use crate::theme::Theme;

fn inventory_with_owner_error(mut value: serde_json::Value, error: &str) -> serde_json::Value {
    if let Some(items) = value.get_mut("pending").and_then(|p| p.as_array_mut()) {
        items.push(format!("Owner unavailable: {error}").into());
    }
    value
}

fn inventory_from_read_reply(reply: serde_json::Value, expected_project: &str) -> Result<serde_json::Value, String> {
    let value = reply.get("inventory").ok_or("Invalid documentation inventory reply")?;
    if value.is_null() { return Ok(serde_json::Value::Null); }
    let inventory: mast_proto::project_document_inventory::DocumentationInventory = serde_json::from_value(value.clone())
        .map_err(|_| "Invalid documentation inventory reply")?;
    if inventory.project_id != expected_project || [&inventory.project_id, &inventory.task_id, &inventory.destination_id, &inventory.owner_device_id].iter().any(|id| id.trim().is_empty())
        || inventory.artifacts.iter().any(|item| item.id.trim().is_empty() || item.owner_item_id.trim().is_empty())
    {
        return Err("Invalid documentation inventory reply".into());
    }
    Ok(value.clone())
}

/// "Nov 30, 2026 at 14:05" in the local time zone, or "Not yet checked".
fn recorded_label(observed_at: Option<i64>) -> String {
    observed_at
        .filter(|at| *at > 0)
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|time| time.with_timezone(&chrono::Local).format("%b %-d, %Y at %H:%M").to_string())
        .unwrap_or_else(|| "Not yet checked".into())
}

fn count_label(count: usize, noun: &str) -> String {
    if count == 1 { format!("1 {noun}") } else { format!("{count} {noun}s") }
}

impl WorkItemDetails {
    pub(super) fn scan_documentation(&mut self, cx: &mut Context<Self>) {
        if self.documentation_inventory_loading { return; }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.error = Some("Engine not connected".into());
            cx.notify();
            return;
        };
        self.documentation_inventory_loading = true;
        let device_id = self.snapshot.as_ref().and_then(|snapshot| snapshot.execution_space.as_ref()).map(|space| space.device_id.clone()).filter(|id| !id.is_empty());
        let device_available = device_id.is_some();
        let params = serde_json::json!({"spaceId": self.space_id, "projectId": self.item_id, "targetDeviceId": device_id});
        let local_params = serde_json::json!({"spaceId": self.space_id, "projectId": self.item_id});
        let expected_project = self.item_id.clone();
        cx.spawn(async move |this, cx| {
            let read = engine.client().call_as::<serde_json::Value>(mast_rpc::methods::READ_PROJECT_DOCUMENT_INVENTORY, local_params).await
                .map_err(|e| e.to_string()).and_then(|reply| inventory_from_read_reply(reply, &expected_project));
            let result = match read {
                Ok(value) if (value.is_null() || value["observedAt"].as_i64() == Some(0)) && device_available => {
                    let mut scan = params;
                    scan["scan"] = true.into();
                    match engine.client().call_as::<serde_json::Value>(mast_rpc::methods::PROJECT_DOCUMENT_INVENTORY, scan).await {
                        Ok(completed) => Ok(completed),
                        Err(error) if !value.is_null() => Ok(inventory_with_owner_error(value, &error.to_string())),
                        Err(error) => Err(error.to_string()),
                    }
                }
                Ok(value) if value.is_null() => Err("Project owner unavailable; inventory is pending".to_owned()),
                result => result,
            };
            this.update(cx, |this, cx| {
                this.documentation_inventory_loading = false;
                match result {
                    Ok(value) => this.documentation_inventory = Some(value),
                    Err(error) => this.error = Some(error.to_string()),
                }
                cx.notify();
            }).ok();
        }).detach();
        cx.notify();
    }

    /// The recorded inventory: when it was taken, the documents, what is still
    /// pending and, when several owners claim the project, each owner's view.
    /// `None` until an inventory exists.
    pub(super) fn render_documentation_section(
        &mut self,
        _item: &WorkItemView,
        _snapshot: &WorkOutlineSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let inventory = self.documentation_inventory.as_ref()?;
        let strings = |key: &str, field: &str| -> Vec<String> {
            inventory
                .get(key)
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
                .filter_map(|entry| match field {
                    "" => entry.as_str(),
                    field => entry.get(field).and_then(|v| v.as_str()),
                })
                .map(str::to_owned)
                .collect()
        };
        let titles = strings("artifacts", "title");
        let pending = strings("pending", "");
        let claims = inventory.get("claims").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        let task_id = inventory.get("taskId").and_then(|v| v.as_str()).map(str::to_owned);
        let observed_at = recorded_label(inventory.get("observedAt").and_then(|v| v.as_i64()));
        let mut summary = vec![SummaryChip::neutral(count_label(titles.len(), "document"))];
        if !pending.is_empty() {
            summary.push(SummaryChip::new(format!("{} pending", pending.len()), SummaryTone::Warning));
        }
        Some(self.section("documentation", "Documentation", summary, false, theme, cx, move |this, cx| {
            let space_id = this.space_id.clone();
            let mut section = crate::components::outline_detail_section(theme).child(
                crate::components::outline_detail_row(theme)
                    .child(crate::components::outline_detail_row_text(format!("Recorded: {observed_at}"), theme))
                    .when_some(task_id, |row, task_id| {
                        row.child(
                            crate::work_outline::hints::details_button("project-document-task", "Open inventory task", theme)
                                .debug_selector(|| "project-document-task".into())
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(DetailsEvent::OpenItem { space_id: space_id.clone(), item_id: task_id.clone() });
                                })),
                        )
                    }),
            );
            for title in titles {
                section = section.child(
                    crate::components::outline_detail_row(theme)
                        .child(crate::components::outline_detail_row_text(title, theme)),
                );
            }
            for line in pending {
                section = section.child(crate::components::outline_secondary_text(format!("Pending: {line}"), theme));
            }
            if claims.len() > 1 {
                for claim in claims {
                    let owner = claim["ownerDeviceId"].as_str().unwrap_or("Unknown owner");
                    let when = recorded_label(claim["observedAt"].as_i64());
                    let titles = claim["artifacts"].as_array().into_iter().flatten().filter_map(|a| a["title"].as_str()).collect::<Vec<_>>().join(", ");
                    let gaps = claim["pending"].as_array().into_iter().flatten().filter_map(|p| p.as_str()).collect::<Vec<_>>().join("; ");
                    section = section.child(
                        crate::components::outline_detail_section(theme)
                            .child(crate::components::outline_secondary_text(format!("Owner {owner} · {when}"), theme))
                            .child(crate::components::outline_secondary_text(format!("Documents: {titles}"), theme))
                            .child(crate::components::outline_secondary_text(format!("Pending: {gaps}"), theme)),
                    );
                }
            }
            section.into_any_element()
        }))
    }
}

#[cfg(test)]
mod inventory_tests {
    #[test]
    fn owner_failure_keeps_pending_task_link() {
        let reservation = serde_json::json!({"taskId": "task", "observedAt": 0, "pending": ["Creation pending"]});
        let shown = super::inventory_with_owner_error(reservation, "offline");
        assert_eq!(shown["taskId"], "task");
        assert!(shown["pending"].as_array().unwrap().iter().any(|v| v == "Owner unavailable: offline"));
    }

    #[test]
    fn unexpected_read_reply_is_an_error_not_an_absent_inventory() {
        assert!(super::inventory_from_read_reply(serde_json::json!({"taskId": "legacy"}), "p").is_err());
        assert!(super::inventory_from_read_reply(serde_json::json!({"inventory": {}}), "p").is_err());
        assert!(super::inventory_from_read_reply(serde_json::json!({"inventory": {"taskId": "x", "observedAt": 0}}), "p").is_err());
        assert!(super::inventory_from_read_reply(serde_json::json!({"inventory": null}), "p").unwrap().is_null());
    }

    #[test]
    fn counts_read_in_the_singular_and_the_plural() {
        assert_eq!(super::count_label(1, "document"), "1 document");
        assert_eq!(super::count_label(0, "document"), "0 documents");
        assert_eq!(super::count_label(3, "document"), "3 documents");
    }
}
