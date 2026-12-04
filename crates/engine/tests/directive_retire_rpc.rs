//! `ImportDirectives`, `DismissDirectiveCopy` and `DismissOwedUpdate` against a
//! real (offline) engine over the in-memory RPC transport (matrix A5, A9, D11).

use std::sync::Arc;

use mast_engine::{EngineCore, HarnessRegistry};
use mast_proto::HarnessId;
use mast_rpc::methods;
use serde_json::{Value, json};

fn assemble(dir: &std::path::Path) -> EngineCore {
    std::fs::create_dir_all(dir).expect("create data dir");
    std::fs::write(dir.join("device-id"), "dev-a").expect("write device id");
    EngineCore::assemble(dir, Arc::new(HarnessRegistry::new()), HarnessId::Mock, None)
        .expect("engine core assembles")
}

async fn seed(client: &mast_rpc::RpcClient, path: &std::path::Path) {
    client
        .call(methods::MUTATE, json!({"op": "createSpace", "spaceId": "space-1", "deviceId": "dev-a", "path": path}))
        .await
        .unwrap();
    client
        .call(methods::MUTATE, json!({"op": "createChat", "chatId": "chat-1", "deviceId": "dev-a", "spaceId": "space-1"}))
        .await
        .unwrap();
    for (n, text) in ["Be concise", "Write the changelog in the present tense"].into_iter().enumerate() {
        client
            .call(
                methods::WORK_OUTLINE_MUTATE,
                json!({
                    "op": "createWorkItemInstruction", "spaceId": "space-1",
                    "scope": {"type": "spaceRoot"}, "text": text, "operationId": format!("op-instruction-{n}"),
                }),
            )
            .await
            .unwrap();
    }
}

async fn list(client: &mast_rpc::RpcClient) -> Vec<Value> {
    let reply: Value = client.call(methods::LIST_DIRECTIVES, json!({"spaceId": "space-1"})).await.unwrap();
    reply["directives"].as_array().cloned().unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_user_started_import_writes_only_proposals_by_the_system_and_is_idempotent() {
    let tmp = tempfile::tempdir().unwrap();
    let core = assemble(&tmp.path().join("data"));
    let client = mast_rpc::memory_client(core.rpc_service());
    seed(&client, tmp.path()).await;

    let first: Value = client.call(methods::IMPORT_DIRECTIVES, json!({"spaceId": "space-1"})).await.unwrap();
    let created = first["created"].as_array().unwrap();
    assert_eq!(created.len(), 2, "both instructions are proposed: {first}");

    let rows = list(&client).await;
    assert_eq!(rows.len(), 2);
    for row in &rows {
        // Ledger v2: imports are in force unapproved, at the lowest weight.
        assert_eq!(row["status"]["state"], "active", "{row}");
        assert_eq!((row["approved"].as_bool(), row["weight"].as_str()), (Some(false), Some("unapproved")), "{row}");
        assert!(row["review"].is_null(), "no approval is recorded: {row}");
        assert_eq!(row["createdBy"]["kind"], "system", "the scanner writes as the system actor: {row}");
        assert_eq!(row["source"]["kind"], "instruction");
    }

    // A second run, with a new operation id by construction, adds nothing.
    let second: Value = client.call(methods::IMPORT_DIRECTIVES, json!({"spaceId": "space-1"})).await.unwrap();
    assert!(second["created"].as_array().unwrap().is_empty(), "{second}");
    assert_eq!(second["unchanged"], 2);
    assert_eq!(list(&client).await.len(), 2);
    core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn importing_into_an_unknown_space_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let core = assemble(&tmp.path().join("data"));
    let client = mast_rpc::memory_client(core.rpc_service());
    let refused = client.call(methods::IMPORT_DIRECTIVES, json!({"spaceId": "no-such-space"})).await;
    assert!(refused.is_err());
    core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn dismissing_an_update_this_device_does_not_host_changes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let core = assemble(&tmp.path().join("data"));
    let client = mast_rpc::memory_client(core.rpc_service());
    seed(&client, tmp.path()).await;
    let error = client
        .call(
            methods::DISMISS_OWED_UPDATE,
            json!({"spaceId": "space-1", "projectItemId": "project-x", "docId": "repo:docs/a.md", "key": "directive:d1"}),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("notHostedHere"), "{error}");
    core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_user_dismissal_of_a_copy_acts_once_and_never_touches_a_file() {
    let tmp = tempfile::tempdir().unwrap();
    let core = assemble(&tmp.path().join("data"));
    let client = mast_rpc::memory_client(core.rpc_service());
    seed(&client, tmp.path()).await;
    let note = tmp.path().join("note.md");
    std::fs::write(&note, "unchanged\n").unwrap();
    let directive: Value = client
        .call(
            methods::PROPOSE_DIRECTIVE,
            json!({"spaceId": "space-1", "scope": {"scope": "spaceRoot"}, "kind": "decision", "text": "Use slot a.", "operationId": "dir-1"}),
        )
        .await
        .unwrap();
    let directive_id = directive["directiveId"].as_str().unwrap().to_owned();
    let copy: Value = client
        .call(
            methods::RECORD_DIRECTIVE_COPY,
            json!({"directiveId": directive_id, "kind": "claudeMemory", "locator": note, "deviceId": "gone-device", "operationId": "copy-1"}),
        )
        .await
        .unwrap();
    let copy_id = copy["directiveCopyId"].as_str().unwrap().to_owned();

    let dismiss = || client.call(methods::DISMISS_DIRECTIVE_COPY, json!({"copyId": copy_id, "operationId": "dismiss-1"}));
    dismiss().await.unwrap();
    dismiss().await.unwrap();
    let rows = list(&client).await;
    let stored = &rows.iter().find(|r| r["id"] == directive_id.as_str()).unwrap()["copies"][0];
    assert_eq!(stored["retirement"]["outcome"], "dismissed");
    assert_eq!(std::fs::read_to_string(&note).unwrap(), "unchanged\n");
    core.shutdown().await;
}
