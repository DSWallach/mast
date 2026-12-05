//! Planning artifacts (phase 1) against a real offline engine and temp git
//! repositories: location (primary repository main checkout, never a
//! worktree; submodule exclude via `--git-path`), publish / revisions /
//! idempotency / identity, plan pinning and `artifact_get_plan`, fragment
//! and preview pairs, options manifests, the marker fallback, the watcher,
//! promote, register, render-check routing, and agent scoping.

#![allow(clippy::disallowed_methods)] // spawn sites here are tests/build scripts (post-mortem P3)
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use mast_engine::agent_tools::AgentTokenLease;
use mast_engine::{EngineCore, EngineProfile, HarnessRegistry};
use mast_proto::artifacts::{EDITED_WITHOUT_NOTE, IMPORTED_NOTE};
use mast_proto::{ArtifactKind, ArtifactView, ArtifactsSnapshot, HarnessId, derive_id, roles};
use mast_rpc::{RpcClient, methods};

const SPACE: &str = "space-1";
const CHAT: &str = "chat-agent";
const OTHER_CHAT: &str = "chat-other";
const LONE_CHAT: &str = "chat-lone";

fn git(dir: &Path, args: &[&str]) -> String {
    let output = mast_harness::git_command()
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn git_init(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["config", "user.email", "t@example.com"]);
    git(dir, &["config", "user.name", "t"]);
    std::fs::write(dir.join("README.md"), "readme\n").unwrap();
    git(dir, &["add", "README.md"]);
    git(dir, &["commit", "-q", "-m", "root"]);
}

struct Rig {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    store_root: PathBuf,
    core: EngineCore,
    client: RpcClient,
    /// The Space folder: a git repository's main checkout.
    space_path: PathBuf,
    /// A linked worktree of the Space repository (the agent's cwd).
    worktree: PathBuf,
    item: String,
    other_item: String,
    _leases: Vec<AgentTokenLease>,
    token: String,
    other_token: String,
    lone_token: String,
}

async fn mutate(client: &RpcClient, params: Value) {
    client.call(methods::MUTATE, params).await.unwrap();
}

async fn outline(client: &RpcClient, params: Value) -> Value {
    client
        .call(methods::WORK_OUTLINE_MUTATE, params)
        .await
        .unwrap()
}

async fn rig() -> Rig {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let space_path = root.join("project");
    git_init(&space_path);
    let worktree = root.join("project-wt");
    git(
        &space_path,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "agent",
            worktree.to_str().unwrap(),
        ],
    );
    let profile = EngineProfile::development(
        &root.join("data"),
        mast_engine::DEFAULT_ORG_ID,
        mast_engine::DEFAULT_USER_ID,
    );
    let store_root = profile.store_root().to_path_buf();
    let core = EngineCore::assemble_with_profile(
        profile,
        Arc::new(HarnessRegistry::new()),
        HarnessId::Mock,
        None,
    )
    .expect("engine core assembles");
    let client = mast_rpc::memory_client(core.rpc_service());
    mutate(
        &client,
        json!({ "op": "createSpace", "spaceId": SPACE, "deviceId": core.device_id,
                "path": space_path.to_string_lossy() }),
    )
    .await;
    for chat in [CHAT, OTHER_CHAT, LONE_CHAT] {
        mutate(
            &client,
            json!({ "op": "createChat", "chatId": chat, "spaceId": SPACE,
                    "deviceId": core.device_id, "cwd": worktree.to_string_lossy() }),
        )
        .await;
    }
    outline(
        &client,
        json!({ "op": "createWorkItem", "spaceId": SPACE, "title": "Receiving flow: v2",
                "operationId": "op-item" }),
    )
    .await;
    outline(
        &client,
        json!({ "op": "createWorkItem", "spaceId": SPACE, "title": "Other work",
                "operationId": "op-other" }),
    )
    .await;
    let item = derive_id("op-item", roles::ITEM);
    let other_item = derive_id("op-other", roles::ITEM);
    // New chats get a default work item; detach the lone chat so it has none.
    outline(
        &client,
        json!({ "op": "removeChatFromWorkItem", "chatId": LONE_CHAT,
                "operationId": "op-detach-lone" }),
    )
    .await;
    for (chat, target, op) in [
        (CHAT, &item, "op-assign-1"),
        (OTHER_CHAT, &other_item, "op-assign-2"),
    ] {
        outline(
            &client,
            json!({ "op": "assignChatToWorkItem", "chatId": chat, "workItemId": target,
                    "operationId": op }),
        )
        .await;
    }
    let tokens = core.sessions.agent_tokens();
    let lease = tokens.mint(CHAT, "run-1", SPACE, &core.device_id);
    let other = tokens.mint(OTHER_CHAT, "run-2", SPACE, &core.device_id);
    let lone = tokens.mint(LONE_CHAT, "run-3", SPACE, &core.device_id);
    let token = lease.token().to_owned();
    let other_token = other.token().to_owned();
    let lone_token = lone.token().to_owned();
    Rig {
        _tmp: tmp,
        root,
        store_root,
        core,
        client,
        space_path,
        worktree,
        item,
        other_item,
        _leases: vec![lease, other, lone],
        token,
        other_token,
        lone_token,
    }
}

async fn tool(rig: &Rig, token: &str, name: &str, arguments: Value) -> Result<Value, String> {
    rig.client
        .call(
            mast_proto::agent_tools::TOOL_CALL_METHOD,
            json!({ "token": token, "tool": name, "arguments": arguments }),
        )
        .await
        .map_err(|e| e.to_string())
}

async fn publish(rig: &Rig, token: &str, arguments: Value) -> Value {
    tool(rig, token, "artifact_publish", arguments)
        .await
        .unwrap()
}

fn artifact(rig: &Rig, id: &str) -> ArtifactView {
    rig.core.workspace.artifact(id).expect("artifact row")
}

#[tokio::test(flavor = "multi_thread")]
async fn review_publish_and_get_validate_identity_and_scope() {
    let rig = rig().await;
    let base = git(&rig.worktree, &["rev-parse", "HEAD"]);
    std::fs::write(rig.worktree.join("README.md"), "changed\n").unwrap();
    git(&rig.worktree, &["commit", "-qam", "change"]);
    let head = git(&rig.worktree, &["rev-parse", "HEAD"]);
    let review = json!({
        "schema": "mast.review/v1",
        "pr": {"repo": "owner/repo", "number": 42, "headSha": head, "baseSha": base},
        "summary": "Changes the readme.", "steps": [], "questions": [],
        "highlights": [{"kind": "risk", "severity": "low", "text": "Check the change",
            "anchor": {"file": "README.md", "side": "right", "startLine": 1, "endLine": 1}}],
        "suggestedComments": [{"id": "suggestion-1", "body": "Check this", "severity": "low",
            "suggestion": "changed", "anchor": {"file": "README.md", "side": "right", "startLine": 1, "endLine": 1}}]
    });
    let url = "https://github.com/owner/repo/pull/42";
    let reply = tool(
        &rig,
        &rig.token,
        "review_publish",
        json!({
            "prUrl": url, "headSha": head, "review": review
        }),
    )
    .await
    .unwrap();
    let id = reply["artifactId"].as_str().unwrap();
    assert_eq!(artifact(&rig, id).kind, ArtifactKind::Review);
    let read = tool(&rig, &rig.token, "review_get", json!({"prUrl": url}))
        .await
        .unwrap();
    assert_eq!(read["artifactId"], id);
    assert_eq!(read["review"]["summary"], "Changes the readme.");
    assert_eq!(read["review"]["suggestedComments"][0]["id"], "suggestion-1");
    assert_eq!(read["review"]["suggestedComments"][0]["suggestion"], "changed");
    assert_eq!(
        read["review"]["highlights"][0]["anchor"]["hunkHash"]
            .as_str()
            .unwrap()
            .len(),
        64
    );
    git(
        &rig.worktree,
        &["update-ref", "refs/remotes/origin/review", &head],
    );
    rig.core
        .workspace
        .update_chat_diff_targets(CHAT, |row| {
            row.ref_targets.push(mast_proto::StoredRefDiffTarget {
                id: "pr-42".into(),
                kind: mast_proto::RefDiffKind::Pr,
                path: rig.worktree.to_string_lossy().into_owned(),
                repo_id: "repo-test".into(),
                head_branch: "review".into(),
                head_ref: "refs/remotes/origin/review".into(),
                base_branch: "main".into(),
                base_ref: "refs/heads/main".into(),
                pr_number: Some(42),
                pr_url: Some(url.into()),
                bound_at: 0,
            });
        })
        .unwrap();
    let fresh = tool(&rig, &rig.token, "review_get", json!({"prUrl": url}))
        .await
        .unwrap();
    assert_eq!(fresh["stale"], false);
    assert_eq!(fresh["currentHeadSha"], head);
    std::fs::write(rig.worktree.join("README.md"), "changed again\n").unwrap();
    git(&rig.worktree, &["commit", "-qam", "advance head"]);
    let advanced = git(&rig.worktree, &["rev-parse", "HEAD"]);
    git(
        &rig.worktree,
        &["update-ref", "refs/remotes/origin/review", &advanced],
    );
    let stale = tool(&rig, &rig.token, "review_get", json!({"prUrl": url}))
        .await
        .unwrap();
    assert_eq!(stale["artifactId"], id);
    assert_eq!(stale["stale"], true);
    assert_eq!(stale["currentHeadSha"], advanced);
    assert_eq!(stale["review"]["pr"]["headSha"], head);
    let other = tool(&rig, &rig.other_token, "review_get", json!({"prUrl": url}))
        .await
        .unwrap();
    assert!(other["artifactId"].is_null());

    let mut wrong = review.clone();
    wrong["pr"]["number"] = json!(43);
    let error = tool(
        &rig,
        &rig.token,
        "review_publish",
        json!({
            "prUrl": url, "headSha": head, "review": wrong
        }),
    )
    .await
    .unwrap_err();
    assert!(error.contains("does not match prUrl"), "{error}");
    // An anchor outside the diff no longer refuses the review (C10): it is
    // dropped, or moved onto a nearby hunk, and the reply warns about it.
    assert!(reply.get("warnings").is_none(), "{reply}");
    let mut bad_anchor = review.clone();
    bad_anchor["highlights"][0]["anchor"]["file"] = json!("missing.txt");
    let published = tool(
        &rig,
        &rig.token,
        "review_publish",
        json!({
            "prUrl": url, "headSha": head, "review": bad_anchor
        }),
    )
    .await
    .unwrap();
    let warning = published["warnings"][0].as_str().unwrap();
    assert!(
        warning.starts_with("review.highlights[0]: dropped anchor missing.txt:1-1 (right)")
            && warning.contains("Valid hunks per file")
            && warning.contains("README.md"),
        "{published}"
    );
    let read = tool(&rig, &rig.token, "review_get", json!({"prUrl": url})).await.unwrap();
    assert_eq!(read["review"]["highlights"], json!([]));
    assert_eq!(read["review"]["suggestedComments"][0]["id"], "suggestion-1");
    let mut near_suggestion = review.clone();
    near_suggestion["suggestedComments"][0]["anchor"]["startLine"] = json!(3);
    near_suggestion["suggestedComments"][0]["anchor"]["endLine"] = json!(3);
    let published = tool(&rig, &rig.token, "review_publish", json!({"prUrl":url, "headSha":head, "review":near_suggestion})).await.unwrap();
    let warning = published["warnings"][0].as_str().unwrap();
    assert!(warning.starts_with("review.suggestedComments[0]: re-anchored README.md:3-3 (right) to 1-1"), "{published}");
    let read = tool(&rig, &rig.token, "review_get", json!({"prUrl": url})).await.unwrap();
    assert_eq!(read["review"]["suggestedComments"][0]["anchor"]["startLine"], 1);
    let mut bad_suggestion = review.clone();
    bad_suggestion["suggestedComments"][0]["anchor"]["startLine"] = json!(999);
    bad_suggestion["suggestedComments"][0]["anchor"]["endLine"] = json!(999);
    let published = tool(&rig, &rig.token, "review_publish", json!({"prUrl":url, "headSha":head, "review":bad_suggestion})).await.unwrap();
    let warning = published["warnings"][0].as_str().unwrap();
    assert!(warning.contains("dropped anchor README.md:999-999 (right)") && warning.contains("Valid right hunks in README.md: 1-1"), "{published}");
    // A step's hunk outside the diff is structural and still refuses it.
    let mut bad_step = review.clone();
    bad_step["steps"] = json!([{"id": "s1", "title": "Readme", "file": "README.md", "hunks": [{"newStart": 40, "newEnd": 41}],
        "what": "Changes it", "why": "Docs", "risk": "low", "riskNote": "None", "tags": []}]);
    let error = tool(&rig, &rig.token, "review_publish", json!({"prUrl":url, "headSha":head, "review":bad_step})).await.unwrap_err();
    assert!(error.contains("Invalid step hunk README.md:40-41") && error.contains("Usage of review_publish"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn branch_review_publish_validates_range_anchors() {
    let rig = rig().await;
    let base = git(&rig.worktree, &["rev-parse", "HEAD"]);
    std::fs::write(rig.worktree.join("README.md"), "branch change\n").unwrap();
    git(&rig.worktree, &["commit", "-qam", "branch change"]);
    let head = git(&rig.worktree, &["rev-parse", "HEAD"]);
    let target = json!({"kind": "branch", "repo": "owner/repo", "checkoutPath": rig.worktree, "branch": "feature", "baseRef": base, "headSha": head});
    let review = json!({"schema": "mast.review/v1", "summary": "Change readme", "steps": [], "questions": [], "suggestedComments": [],
        "highlights": [{"kind": "risk", "severity": "low", "text": "Check", "anchor": {"file": "README.md", "side": "right", "startLine": 1, "endLine": 1}}]});
    let reply = tool(
        &rig,
        &rig.token,
        "review_publish",
        json!({"target": target, "review": review}),
    )
    .await
    .unwrap();
    let read = tool(&rig, &rig.token, "review_get", json!({}))
        .await
        .unwrap();
    assert_eq!(read["artifactId"], reply["artifactId"]);
    assert_eq!(read["review"]["target"]["branch"], "feature");
    let selected = tool(&rig, &rig.token, "review_get", json!({"target": target}))
        .await
        .unwrap();
    assert_eq!(selected["artifactId"], reply["artifactId"]);
    let mut other_target = target.clone();
    other_target["branch"] = json!("other");
    assert!(
        tool(
            &rig,
            &rig.token,
            "review_get",
            json!({"target": other_target})
        )
        .await
        .unwrap()["artifactId"]
            .is_null()
    );
    let path = PathBuf::from(reply["storedPath"].as_str().unwrap());
    let mut legacy: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    legacy["highlights"][0]["anchor"]["hunkHash"] = json!("legacy-patch-hash");
    std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
    let content: mast_proto::ArtifactContentReply = serde_json::from_value(
        rig.client
            .call(
                methods::ARTIFACT_CONTENT,
                json!({"artifactId": reply["artifactId"]}),
            )
            .await
            .unwrap(),
    )
    .unwrap();
    let normalized: Value = serde_json::from_str(&content.content).unwrap();
    assert_ne!(
        normalized["highlights"][0]["anchor"]["hunkHash"],
        "legacy-patch-hash"
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&std::fs::read(path).unwrap()).unwrap()["highlights"][0]["anchor"]
            ["hunkHash"],
        "legacy-patch-hash"
    );
    let mut invalid = review.clone();
    invalid["highlights"][0]["anchor"]["file"] = json!("missing");
    let published = tool(
        &rig,
        &rig.token,
        "review_publish",
        json!({"target": target, "review": invalid}),
    )
    .await
    .unwrap();
    let warning = published["warnings"][0].as_str().unwrap();
    assert!(
        warning.contains("Valid hunks per file") && warning.contains("README.md"),
        "{published}"
    );
    git(
        &rig.worktree,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/owner/repo.git",
        ],
    );
    let mut repo_only = target.clone();
    repo_only.as_object_mut().unwrap().remove("checkoutPath");
    tool(
        &rig,
        &rig.token,
        "review_publish",
        json!({"target": repo_only, "review": review}),
    )
    .await
    .unwrap();
    let mut path_only = target.clone();
    path_only.as_object_mut().unwrap().remove("repo");
    assert!(
        !tool(&rig, &rig.token, "review_get", json!({"target": path_only}))
            .await
            .unwrap()["artifactId"]
            .is_null()
    );
}

/// `<profile store>/artifacts/<id>/<hash>` somewhere under the data dir.
fn find_snapshot(dir: &Path, id: &str, hash: &str) -> Option<PathBuf> {
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = find_snapshot(&path, id, hash) {
                return Some(found);
            }
        } else if path.file_name().and_then(|n| n.to_str()) == Some(hash)
            && path
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                == Some(id)
        {
            return Some(path);
        }
    }
    None
}

fn item_folder(rig: &Rig) -> PathBuf {
    rig.space_path
        .join(".mast/artifacts")
        .join(format!("receiving-flow-v2-{}", &rig.item[..8]))
}

#[tokio::test(flavor = "multi_thread")]
async fn publish_copies_into_the_main_checkout_and_records_revisions_idempotently() {
    let rig = rig().await;
    // The agent writes in its worktree; the artifact lands in the MAIN
    // checkout (the Space repository), never the worktree.
    let source = rig.worktree.join("work/plan.md");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::write(&source, "# Plan v1\n").unwrap();
    let first = publish(
        &rig,
        &rig.token,
        json!({ "path": "work/plan.md", "title": "Receiving flow — plan", "role": "plan",
                "note": "first cut", "idempotencyKey": "plan-1" }),
    )
    .await;
    let id = first["artifactId"].as_str().unwrap().to_owned();
    assert_eq!(first["revision"], 1);
    assert_eq!(first["url"], format!("mast-artifact:{id}"));
    assert_eq!(first["changed"], true);
    let stored = PathBuf::from(first["storedPath"].as_str().unwrap());
    assert_eq!(stored, item_folder(&rig).join("plan.md"));
    assert!(!stored.starts_with(&rig.worktree));
    assert_eq!(std::fs::read_to_string(&stored).unwrap(), "# Plan v1\n");
    // `.mast/` is excluded once (and never `.zeron/`) and the checkout stays clean.
    let exclude = std::fs::read_to_string(rig.space_path.join(".git/info/exclude")).unwrap();
    assert_eq!(exclude.matches(".mast/").count(), 1, "{exclude}");
    assert_eq!(exclude.matches(".zeron/").count(), 0, "{exclude}");
    assert!(!rig.space_path.join(".gitignore").exists());
    assert_eq!(git(&rig.space_path, &["status", "--porcelain"]), "");

    let row = artifact(&rig, &id);
    assert_eq!(row.work_item_id.as_deref(), Some(rig.item.as_str()));
    assert_eq!(row.chat_id.as_deref(), Some(CHAT));
    assert_eq!(row.kind, ArtifactKind::Markdown);
    assert_eq!(row.role.as_deref(), Some("plan"));
    assert_eq!(row.revisions[0].note, "first cut");
    assert_eq!(row.revisions[0].by.chat_id.as_deref(), Some(CHAT));
    assert_eq!(row.origin_path.as_deref(), Some(source.to_str().unwrap()));
    let snapshot = find_snapshot(&rig.root.join("data"), &id, &row.revisions[0].hash);
    assert!(snapshot.is_some(), "no profile-store snapshot for {id}");
    assert!(
        snapshot.unwrap().ends_with(
            Path::new("artifacts")
                .join(&id)
                .join(&row.revisions[0].hash)
        )
    );

    // A retry with the same key returns the first result and writes nothing,
    // even though the file changed meanwhile.
    std::fs::write(&source, "# Plan v2\n").unwrap();
    let retry = publish(
        &rig,
        &rig.token,
        json!({ "path": "work/plan.md", "title": "Receiving flow — plan", "role": "plan",
                "note": "first cut", "idempotencyKey": "plan-1" }),
    )
    .await;
    assert_eq!(retry["artifactId"], id.as_str());
    assert_eq!(retry["revision"], 1);
    assert_eq!(std::fs::read_to_string(&stored).unwrap(), "# Plan v1\n");

    // A new key with new content: revision 2 of the SAME artifact (same
    // title and role on the same item, title normalized).
    let second = publish(
        &rig,
        &rig.token,
        json!({ "path": source.to_string_lossy(), "title": "  receiving FLOW — plan ",
                "role": "plan", "note": "v2", "idempotencyKey": "plan-2" }),
    )
    .await;
    assert_eq!(second["artifactId"], id.as_str());
    assert_eq!(second["revision"], 2);
    assert_eq!(std::fs::read_to_string(&stored).unwrap(), "# Plan v2\n");
    // Unchanged content: no revision.
    let same = publish(
        &rig,
        &rig.token,
        json!({ "path": "work/plan.md", "title": "Receiving flow — plan", "role": "plan",
                "note": "noop", "idempotencyKey": "plan-3" }),
    )
    .await;
    assert_eq!(same["revision"], 2);
    assert_eq!(same["changed"], false);
    // Another role: another artifact, its file name kept unique in the folder.
    let doc = publish(
        &rig,
        &rig.token,
        json!({ "path": "work/plan.md", "title": "Receiving flow — plan", "role": "doc",
                "note": "copy", "idempotencyKey": "doc-1" }),
    )
    .await;
    assert_ne!(doc["artifactId"], id.as_str());
    let doc_stored = PathBuf::from(doc["storedPath"].as_str().unwrap());
    assert_eq!(doc_stored.parent(), stored.parent());
    assert_ne!(doc_stored, stored);

    // Content reads: current and revision 1.
    let current: mast_proto::ArtifactContentReply = serde_json::from_value(
        rig.client
            .call(methods::ARTIFACT_CONTENT, json!({ "artifactId": id }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(current.content, "# Plan v2\n");
    assert_eq!(current.revision, 2);
    let old: mast_proto::ArtifactContentReply = serde_json::from_value(
        rig.client
            .call(
                methods::ARTIFACT_CONTENT,
                json!({ "artifactId": id, "revision": 1 }),
            )
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(old.content, "# Plan v1\n");
    assert_eq!(old.mime_type, "text/markdown");

    // A second artifact never re-appends the exclude line.
    let exclude = std::fs::read_to_string(rig.space_path.join(".git/info/exclude")).unwrap();
    assert_eq!(exclude.matches(".mast/").count(), 1);
    assert_eq!(exclude.matches(".zeron/").count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn location_follows_the_primary_binding_and_submodules_exclude_via_git_path() {
    let rig = rig().await;
    // A submodule of the Space repository, bound as the item's primary
    // repository: artifacts land in the submodule's checkout, and the
    // exclude goes to the module's own info/exclude.
    let upstream = rig.root.join("upstream");
    git_init(&upstream);
    git(
        &rig.space_path,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            upstream.to_str().unwrap(),
            "lib",
        ],
    );
    git(&rig.space_path, &["commit", "-q", "-m", "add lib"]);
    let sub = rig.space_path.join("lib");
    outline(
        &rig.client,
        json!({ "op": "configureExecution",
                "scope": { "type": "workItem", "workItemId": rig.item },
                "configuration": {
                    "executionRoot": rig.space_path.to_string_lossy(),
                    "bindings": [{ "repoId": "repo:lib", "repoFingerprint": "",
                                   "repoPath": sub.to_string_lossy(),
                                   "member": true, "primary": true }],
                },
                "operationId": "op-config" }),
    )
    .await;
    let source = rig.worktree.join("diagram.mmd");
    std::fs::write(&source, "graph TD; A-->B").unwrap();
    let reply = publish(
        &rig,
        &rig.token,
        json!({ "path": source.to_string_lossy(), "title": "States", "note": "n",
                "idempotencyKey": "k" }),
    )
    .await;
    let stored = PathBuf::from(reply["storedPath"].as_str().unwrap());
    assert!(
        stored.starts_with(sub.join(".mast/artifacts")),
        "{}",
        stored.display()
    );
    assert_eq!(
        artifact(&rig, reply["artifactId"].as_str().unwrap()).kind,
        ArtifactKind::Mermaid
    );
    let module_exclude = rig.space_path.join(".git/modules/lib/info/exclude");
    let text = std::fs::read_to_string(&module_exclude).unwrap();
    assert_eq!(text.matches(".mast/").count(), 1, "{text}");
    assert_eq!(text.matches(".zeron/").count(), 0, "{text}");
    assert_eq!(git(&sub, &["status", "--porcelain"]), "");
    assert!(!sub.join(".gitignore").exists());
    // The superproject's own exclude was not needed.
    let top = std::fs::read_to_string(rig.space_path.join(".git/info/exclude")).unwrap_or_default();
    assert!(!top.contains(".zeron/") && !top.contains(".mast/"));
}

#[tokio::test(flavor = "multi_thread")]
async fn pinning_a_plan_unpins_the_previous_one_and_get_plan_reads_it() {
    let rig = rig().await;
    assert_eq!(
        tool(&rig, &rig.token, "artifact_get_plan", json!({}))
            .await
            .unwrap()["artifactId"],
        Value::Null
    );
    let a = rig.worktree.join("a.md");
    let b = rig.worktree.join("b.md");
    std::fs::write(&a, "# A\n").unwrap();
    std::fs::write(
        &b,
        "# B\n\n> [!question] Q-1 · Merge?\n> blocking: true\n> status: open\n\nFast {unverified}.\n",
    )
    .unwrap();
    let first = publish(
        &rig,
        &rig.token,
        json!({ "path": a.to_string_lossy(), "title": "Plan A", "role": "plan",
                "note": "n", "pinAsPlan": true, "idempotencyKey": "a" }),
    )
    .await;
    let second = publish(
        &rig,
        &rig.token,
        json!({ "path": b.to_string_lossy(), "title": "Plan B", "role": "plan",
                "note": "n", "pinAsPlan": true, "idempotencyKey": "b" }),
    )
    .await;
    let a_id = first["artifactId"].as_str().unwrap();
    let b_id = second["artifactId"].as_str().unwrap();
    assert!(!artifact(&rig, a_id).pinned_as_plan);
    assert!(artifact(&rig, b_id).pinned_as_plan);
    let plan = tool(&rig, &rig.token, "artifact_get_plan", json!({}))
        .await
        .unwrap();
    assert_eq!(plan["artifactId"], b_id);
    assert_eq!(plan["title"], "Plan B");
    assert_eq!(plan["revision"], 1);
    assert!(plan["content"].as_str().unwrap().starts_with("# B"));
    assert_eq!(plan["openQuestions"], 1);
    assert_eq!(plan["unverifiedClaims"], 1);
    assert_eq!(plan["storedPath"], second["storedPath"]);
    // Another item's chat sees no plan.
    assert_eq!(
        tool(&rig, &rig.other_token, "artifact_get_plan", json!({}))
            .await
            .unwrap()["artifactId"],
        Value::Null
    );
    // The user pins A back over RPC.
    let reply = rig
        .client
        .call(
            methods::ARTIFACT_PIN,
            json!({ "artifactId": a_id, "pinned": true }),
        )
        .await
        .unwrap();
    assert_eq!(reply["unpinned"], json!([b_id]));
    assert_eq!(
        tool(&rig, &rig.token, "artifact_get_plan", json!({}))
            .await
            .unwrap()["artifactId"],
        a_id
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn fragments_bring_their_preview_and_options_bring_their_fragments() {
    let rig = rig().await;
    let dir = rig.worktree.join("viz");
    std::fs::create_dir_all(dir.join("opts")).unwrap();
    std::fs::write(dir.join("flow.fragment.html"), "<div>flow</div>").unwrap();
    std::fs::write(
        dir.join("flow.preview.html"),
        "<html><body>flow</body></html>",
    )
    .unwrap();
    // Publishing the preview publishes the fragment (with its preview).
    let reply = publish(
        &rig,
        &rig.token,
        json!({ "path": dir.join("flow.preview.html").to_string_lossy(), "title": "Flow",
                "role": "diagram", "note": "n", "idempotencyKey": "flow" }),
    )
    .await;
    let row = artifact(&rig, reply["artifactId"].as_str().unwrap());
    assert_eq!(row.kind, ArtifactKind::HtmlFragment);
    assert!(row.stored_path.ends_with("flow.fragment.html"));
    let preview = row.preview_path.clone().expect("preview path");
    assert!(preview.ends_with("flow.preview.html"));
    assert_eq!(
        std::fs::read_to_string(&preview).unwrap(),
        "<html><body>flow</body></html>"
    );
    assert_eq!(
        std::fs::read_to_string(&row.stored_path).unwrap(),
        "<div>flow</div>"
    );
    // The preview is readable as a companion.
    let companion = rig
        .client
        .call(
            methods::ARTIFACT_CONTENT,
            json!({ "artifactId": row.id, "companion": "flow.preview.html" }),
        )
        .await
        .unwrap();
    assert_eq!(companion["content"], "<html><body>flow</body></html>");

    // Options: the manifest's fragments are copied next to it.
    std::fs::write(dir.join("opts/a.fragment.html"), "<p>A</p>").unwrap();
    std::fs::write(dir.join("b.fragment.html"), "<p>B</p>").unwrap();
    std::fs::write(
        dir.join("layouts.json"),
        r#"{"title":"Layouts","question":"Q-2","options":[
            {"id":"A","label":"Dense","path":"opts/a.fragment.html"},
            {"id":"B","label":"Grouped","path":"b.fragment.html"}]}"#,
    )
    .unwrap();
    let reply = publish(
        &rig,
        &rig.token,
        json!({ "path": dir.join("layouts.json").to_string_lossy(), "title": "Layouts",
                "kind": "options", "role": "comparison", "note": "n",
                "idempotencyKey": "opts" }),
    )
    .await;
    let row = artifact(&rig, reply["artifactId"].as_str().unwrap());
    assert_eq!(row.kind, ArtifactKind::Options);
    assert_eq!(
        row.companions,
        vec![
            "opts/a.fragment.html".to_owned(),
            "b.fragment.html".to_owned()
        ]
    );
    let folder = Path::new(&row.stored_path).parent().unwrap();
    assert_eq!(
        std::fs::read_to_string(folder.join("opts/a.fragment.html")).unwrap(),
        "<p>A</p>"
    );
    assert_eq!(
        std::fs::read_to_string(folder.join("b.fragment.html")).unwrap(),
        "<p>B</p>"
    );
    // Editing a fragment under an unchanged manifest is a new revision, and
    // each revision keeps its own copy of the option files.
    assert_eq!(reply["revision"], 1);
    std::fs::write(dir.join("opts/a.fragment.html"), "<p>A2</p>").unwrap();
    let again = publish(
        &rig,
        &rig.token,
        json!({ "path": dir.join("layouts.json").to_string_lossy(), "title": "Layouts",
                "kind": "options", "role": "comparison", "note": "tweak A",
                "idempotencyKey": "opts-2" }),
    )
    .await;
    assert_eq!(again["revision"], 2);
    assert_eq!(again["changed"], true);
    let option_at = |revision: Option<u32>| {
        let mut params = json!({ "artifactId": row.id, "companion": "opts/a.fragment.html" });
        if let Some(revision) = revision {
            params["revision"] = json!(revision);
        }
        let client = &rig.client;
        async move { client.call(methods::ARTIFACT_CONTENT, params).await }
    };
    assert_eq!(option_at(None).await.unwrap()["content"], "<p>A2</p>");
    assert_eq!(option_at(Some(2)).await.unwrap()["content"], "<p>A2</p>");
    let old = option_at(Some(1)).await.unwrap();
    assert_eq!(old["content"], "<p>A</p>");
    assert_eq!(old["revision"], 1);
    // Republishing identical content records nothing new.
    let same = publish(
        &rig,
        &rig.token,
        json!({ "path": dir.join("layouts.json").to_string_lossy(), "title": "Layouts",
                "kind": "options", "role": "comparison", "note": "again",
                "idempotencyKey": "opts-3" }),
    )
    .await;
    assert_eq!(same["revision"], 2);
    assert_eq!(same["changed"], false);
    // A revision that predates per-revision files degrades to a clear error.
    let index = find_snapshot(
        &rig.root.join("data"),
        &row.id,
        "revision-1.companions.json",
    )
    .expect("revision 1 option index");
    std::fs::remove_file(&index).unwrap();
    let err = option_at(Some(1)).await.unwrap_err().to_string();
    assert!(err.contains("predates"), "{err}");
    // A manifest escaping its folder is refused.
    std::fs::write(
        dir.join("bad.json"),
        r#"{"options":[{"id":"A","path":"../x.html"}]}"#,
    )
    .unwrap();
    let err = tool(
        &rig,
        &rig.token,
        "artifact_publish",
        json!({ "path": dir.join("bad.json").to_string_lossy(), "title": "Bad",
                "kind": "options", "note": "n", "idempotencyKey": "bad" }),
    )
    .await
    .unwrap_err();
    assert!(err.contains("artifact/invalid"), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn marker_links_and_visualize_references_register_once() {
    let rig = rig().await;
    let file = rig.worktree.join("notes/plan.md");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "# Notes\n").unwrap();
    let fragment = rig.worktree.join("viz.fragment.html");
    std::fs::write(&fragment, "<div>v</div>").unwrap();
    std::fs::write(rig.worktree.join(".env"), "K=v").unwrap();
    let text = format!(
        "Here is [Rollout notes](mast-artifact:notes/plan.md) and \
         [missing](mast-artifact:/nope/x.md) and [secret](mast-artifact:.env).\n\
         visualize{{\"path\":\"{}\",\"title\":\"Viz\"}}\n",
        fragment.display()
    );
    assert_eq!(rig.core.artifacts.import_markers(CHAT, &text), 2);
    let all = rig.core.workspace.artifacts_of_space(SPACE);
    assert_eq!(all.len(), 2, "{all:?}");
    let notes = all.iter().find(|a| a.title == "Rollout notes").unwrap();
    assert_eq!(notes.work_item_id.as_deref(), Some(rig.item.as_str()));
    assert_eq!(notes.revisions[0].note, IMPORTED_NOTE);
    let viz = all.iter().find(|a| a.title == "Viz").unwrap();
    assert_eq!(viz.kind, ArtifactKind::HtmlFragment);
    // Once per (chat, path): a later message linking it again imports
    // nothing, even after the file changed.
    std::fs::write(&file, "# Notes v2\n").unwrap();
    assert_eq!(rig.core.artifacts.import_markers(CHAT, &text), 0);
    // An id link resolves to the existing artifact: nothing is registered.
    let by_id = format!("[Rollout notes](mast-artifact:{})", notes.id);
    assert_eq!(rig.core.artifacts.import_markers(CHAT, &by_id), 0);
    assert_eq!(rig.core.workspace.artifacts_of_space(SPACE).len(), 2);
    // A chat without a work item gets `_chats/<chatId>`.
    let lone = format!("[Lone](mast-artifact:{})", file.display());
    assert_eq!(rig.core.artifacts.import_markers(LONE_CHAT, &lone), 1);
    let lone_row = rig
        .core
        .workspace
        .artifacts_of_space(SPACE)
        .into_iter()
        .find(|a| a.title == "Lone")
        .unwrap();
    assert!(lone_row.work_item_id.is_none());
    assert_eq!(lone_row.folder, format!("_chats/{LONE_CHAT}"));
    assert!(
        lone_row.stored_path.starts_with(
            rig.space_path
                .join(".mast/artifacts/_chats")
                .to_str()
                .unwrap()
        )
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_seeded_legacy_zeron_folder_never_hijacks_new_artifacts() {
    let rig = rig().await;
    // A sibling folder of the item under the pre-rename root.
    let legacy = rig
        .space_path
        .join(".zeron/artifacts")
        .join(format!("receiving-flow-v2-{}", &rig.item[..8]));
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(rig.worktree.join("plan.md"), "v1\n").unwrap();
    let first = publish(
        &rig,
        &rig.token,
        json!({ "path": "plan.md", "title": "Plan", "note": "n", "idempotencyKey": "k1" }),
    )
    .await;
    let stored = PathBuf::from(first["storedPath"].as_str().unwrap());
    assert!(stored.starts_with(rig.space_path.join(".mast/artifacts")), "{stored:?}");
    assert!(!stored.starts_with(rig.space_path.join(".zeron")));
    std::fs::write(rig.worktree.join("notes.md"), "n\n").unwrap();
    let second = publish(
        &rig,
        &rig.token,
        json!({ "path": "notes.md", "title": "Notes", "note": "n", "idempotencyKey": "k2" }),
    )
    .await;
    let stored2 = PathBuf::from(second["storedPath"].as_str().unwrap());
    assert!(stored2.starts_with(rig.space_path.join(".mast/artifacts")), "{stored2:?}");
    assert_eq!(std::fs::read_dir(&legacy).unwrap().count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn legacy_zeron_artifact_links_are_not_imported() {
    let rig = rig().await;
    let file = rig.worktree.join("old-link.md");
    std::fs::write(&file, "# Old\n").unwrap();
    let text = format!("[Old link](zeron-artifact:{})", file.display());
    assert_eq!(rig.core.artifacts.import_markers(CHAT, &text), 0);
    assert!(
        rig.core
            .workspace
            .artifacts_of_space(SPACE)
            .into_iter()
            .all(|a| a.title != "Old link")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn external_edits_become_revisions_without_a_note() {
    let rig = rig().await;
    let source = rig.worktree.join("plan.md");
    std::fs::write(&source, "v1\n").unwrap();
    let reply = publish(
        &rig,
        &rig.token,
        json!({ "path": "plan.md", "title": "Plan", "note": "n", "idempotencyKey": "k" }),
    )
    .await;
    let id = reply["artifactId"].as_str().unwrap();
    // Mast's own write is not an edit.
    assert_eq!(rig.core.artifacts.scan_external_edits(), 0);
    std::fs::write(reply["storedPath"].as_str().unwrap(), "edited by hand\n").unwrap();
    assert_eq!(rig.core.artifacts.scan_external_edits(), 1);
    let row = artifact(&rig, id);
    assert_eq!(row.current_revision, 2);
    assert_eq!(row.revisions[0].note, EDITED_WITHOUT_NOTE);
    assert_eq!(
        row.revisions[0].by.kind,
        mast_proto::WorkOutlineActorKind::System
    );
    assert_eq!(rig.core.artifacts.scan_external_edits(), 0);
}

/// Perf pass 2026-11-17: the 2 s watcher decoded every artifact row on every poll. With
/// nothing changed it must decode them once, not once per poll.
#[tokio::test(flavor = "multi_thread")]
async fn idle_watcher_polls_do_not_re_decode_every_artifact() {
    let rig = rig().await;
    std::fs::write(rig.worktree.join("plan.md"), "v1\n").unwrap();
    publish(
        &rig,
        &rig.token,
        json!({ "path": "plan.md", "title": "Plan", "note": "n", "idempotencyKey": "k" }),
    )
    .await;
    for _ in 0..50 {
        assert_eq!(rig.core.artifacts.scan_external_edits(), 0);
    }
    assert!(
        rig.core.artifacts.watch_index_builds() <= 2,
        "50 idle polls rebuilt the artifact index {} times",
        rig.core.artifacts.watch_index_builds()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn promote_copies_into_docs_plans_without_overwriting() {
    let rig = rig().await;
    let source = rig.worktree.join("plan.md");
    std::fs::write(&source, "v1\n").unwrap();
    let reply = publish(
        &rig,
        &rig.token,
        json!({ "path": "plan.md", "title": "Plan", "note": "n", "idempotencyKey": "k1" }),
    )
    .await;
    let id = reply["artifactId"].as_str().unwrap();
    let promoted = rig
        .client
        .call(methods::ARTIFACT_PROMOTE, json!({ "artifactId": id }))
        .await
        .unwrap();
    let target = rig.space_path.join("docs/plans/plan.md");
    assert_eq!(promoted["promotedPath"], target.to_string_lossy().as_ref());
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "v1\n");
    // Uncommitted.
    assert!(git(&rig.space_path, &["status", "--porcelain"]).contains("docs/"));
    // Same content again: same file.
    let again = rig
        .client
        .call(methods::ARTIFACT_PROMOTE, json!({ "artifactId": id }))
        .await
        .unwrap();
    assert_eq!(again["promotedPath"], promoted["promotedPath"]);
    // New content: the existing file is kept, a suffixed copy is written.
    std::fs::write(&source, "v2\n").unwrap();
    publish(
        &rig,
        &rig.token,
        json!({ "path": "plan.md", "title": "Plan", "note": "n", "idempotencyKey": "k2" }),
    )
    .await;
    let third = rig
        .client
        .call(methods::ARTIFACT_PROMOTE, json!({ "artifactId": id }))
        .await
        .unwrap();
    let suffixed = rig.space_path.join("docs/plans/plan-2.md");
    assert_eq!(third["promotedPath"], suffixed.to_string_lossy().as_ref());
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "v1\n");
    assert_eq!(std::fs::read_to_string(&suffixed).unwrap(), "v2\n");
    assert_eq!(
        artifact(&rig, id).promoted_path.as_deref(),
        Some(suffixed.to_str().unwrap())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn register_imports_an_existing_space_file_as_revision_one() {
    let rig = rig().await;
    let file = rig.space_path.join(".local/old-plan.md");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "# Old\n").unwrap();
    let reply = rig
        .client
        .call(
            methods::ARTIFACT_REGISTER,
            json!({ "spaceId": SPACE, "workItemId": rig.item, "path": ".local/old-plan.md",
                    "role": "plan" }),
        )
        .await
        .unwrap();
    assert_eq!(reply["revision"], 1);
    let row = artifact(&rig, reply["artifactId"].as_str().unwrap());
    assert_eq!(row.title, "old-plan");
    assert_eq!(row.origin_path.as_deref(), Some(file.to_str().unwrap()));
    assert_eq!(row.revisions[0].note, IMPORTED_NOTE);
    assert_eq!(
        row.revisions[0].by.kind,
        mast_proto::WorkOutlineActorKind::User
    );
    assert!(
        row.stored_path
            .starts_with(item_folder(&rig).to_str().unwrap())
    );
    // Outside the Space: refused.
    let outside = rig.root.join("elsewhere.md");
    std::fs::write(&outside, "x").unwrap();
    // Outside the Space: allowed (any regular local file) ...
    let reply = rig
        .client
        .call(
            methods::ARTIFACT_REGISTER,
            json!({ "spaceId": SPACE, "path": outside.to_string_lossy(),
                    "workItemId": rig.item }),
        )
        .await
        .unwrap();
    let row = artifact(&rig, reply["artifactId"].as_str().unwrap());
    assert_eq!(row.title, "elsewhere");
    assert!(
        row.stored_path
            .starts_with(item_folder(&rig).to_str().unwrap())
    );
    // ... unless denied.
    let secret = rig.root.join(".env");
    std::fs::write(&secret, "K=v").unwrap();
    let err = rig
        .client
        .call(
            methods::ARTIFACT_REGISTER,
            json!({ "spaceId": SPACE, "path": secret.to_string_lossy() }),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("artifact/denied"), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn render_checks_route_to_the_ui_or_report_unavailable() {
    let rig = rig().await;
    rig.core
        .artifacts
        .render()
        .set_timeout(Duration::from_secs(5));
    let source = rig.worktree.join("flow.fragment.html");
    std::fs::write(&source, "<div>flow</div>").unwrap();
    let reply = publish(
        &rig,
        &rig.token,
        json!({ "path": "flow.fragment.html", "title": "Flow", "note": "n",
                "idempotencyKey": "k" }),
    )
    .await;
    let id = reply["artifactId"].as_str().unwrap().to_owned();

    // A missing UI returns the same compact shape.
    let result = tool(
        &rig,
        &rig.token,
        "artifact_render_check",
        json!({ "artifactId": id }),
    )
    .await
    .unwrap();
    assert_eq!(result["renderUnavailable"], true);
    assert_eq!(result["screenshots"], json!([]));
    assert!(
        result["warnings"][0]
            .as_str()
            .unwrap()
            .contains("no Mast window")
    );

    // A fake headed UI subscribes and answers.
    let ui = mast_rpc::memory_client(rig.core.rpc_service());
    let mut requests = ui
        .subscribe(
            methods::WATCH_ARTIFACT_RENDER_REQUESTS,
            json!({ "client": "test-ui" }),
        )
        .await
        .unwrap();
    let responder = tokio::spawn(async move {
        let item = requests.recv().await.unwrap();
        let request: mast_proto::ArtifactRenderRequest = serde_json::from_value(item).unwrap();
        assert_eq!(request.kind, ArtifactKind::HtmlFragment);
        assert_eq!(request.content, "<div>flow</div>");
        assert_eq!(request.viewport.width, 900);
        let accepted = ui
            .call(
                methods::ARTIFACT_RENDER_RESULT,
                json!({ "requestId": request.request_id,
                        "result": { "screenshotPngBase64": "iVBORw0KGgo=",
                                    "errors": [], "warnings": ["horizontal overflow"] } }),
            )
            .await
            .unwrap();
        assert_eq!(accepted["accepted"], true);
        // The single `viewport` replaced the default list.
        assert_eq!(request.viewports.len(), 1);
        assert_eq!(request.viewports[0].width, 900);
        assert!(request.themes == [mast_proto::ArtifactRenderTheme::System]);

        // Second check: the defaults (narrow + wide) and both themes.
        let item = requests.recv().await.unwrap();
        let request: mast_proto::ArtifactRenderRequest = serde_json::from_value(item).unwrap();
        let labels: Vec<_> = request
            .viewports
            .iter()
            .map(|v| v.label.clone().unwrap())
            .collect();
        assert_eq!(labels, ["narrow", "wide"]);
        assert_eq!(
            (request.viewports[0].width, request.viewports[1].width),
            (800, 1440)
        );
        assert_eq!(
            request.themes,
            [
                mast_proto::ArtifactRenderTheme::Light,
                mast_proto::ArtifactRenderTheme::Dark
            ]
        );
        assert_eq!(request.viewport.width, 800);
        ui.call(
            methods::ARTIFACT_RENDER_RESULT,
            json!({ "requestId": request.request_id,
                    "result": { "errors": [], "warnings": [],
                                "screenshots": [
                                    { "viewport": "narrow", "width": 800, "height": 800,
                                      "theme": "light", "pngBase64": "AAAA" },
                                    { "viewport": "wide", "width": 1440, "height": 900,
                                      "theme": "dark", "pngBase64": "BBBB" } ],
                                "layoutWarnings": [
                                    { "kind": "clippedText", "selector": "p.x",
                                      "textSample": "hi", "viewport": "narrow",
                                      "theme": "light" } ] } }),
        )
        .await
        .unwrap();
        (ui, requests)
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while rig.core.artifacts.render().subscriber_count() == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "UI never registered"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let result = tool(
        &rig,
        &rig.token,
        "artifact_render_check",
        json!({ "artifactId": id, "viewport": { "width": 900, "height": 600 } }),
    )
    .await
    .unwrap();
    assert_eq!(result["renderUnavailable"], false);
    assert_eq!(result["warnings"][0], "horizontal overflow");
    let shot = &result["screenshots"][0];
    assert_eq!(shot["width"], 900);
    assert_eq!(shot["height"], 600);
    assert_eq!(shot["bytes"], 8);
    let path = Path::new(shot["path"].as_str().unwrap());
    assert_eq!(std::fs::read(path).unwrap(), b"\x89PNG\r\n\x1a\n");
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    let result = tool(
        &rig,
        &rig.token,
        "artifact_render_check",
        json!({ "artifactId": id, "themes": ["light", "dark"] }),
    )
    .await
    .unwrap();
    let shots = result["screenshots"].as_array().unwrap();
    assert_eq!(shots.len(), 2);
    assert_eq!(shots[1]["width"], 1440);
    assert_eq!(shots[1]["height"], 900);
    assert_eq!(shots[1]["bytes"], 3);
    assert!(shots[1].get("png").is_none());
    assert!(result.get("screenshot").is_none());
    assert_eq!(result["warnings"][0], "clippedText (narrow, light): p.x");
    let path = Path::new(shots[1]["path"].as_str().unwrap());
    assert_eq!(std::fs::read(path).unwrap(), [4, 16, 65]);
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    let (_ui, _requests) = responder.await.unwrap();

    // Another item's chat may not check this artifact.
    let err = tool(
        &rig,
        &rig.other_token,
        "artifact_render_check",
        json!({ "artifactId": id }),
    )
    .await
    .unwrap_err();
    assert!(err.contains("artifact/forbidden"), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_are_scoped_to_their_chat_and_folders() {
    let rig = rig().await;
    // Directories are not regular files.
    let err = tool(
        &rig,
        &rig.token,
        "artifact_publish",
        json!({ "path": "/etc", "title": "Etc", "note": "n", "idempotencyKey": "k" }),
    )
    .await
    .unwrap_err();
    assert!(err.contains("artifact/denied"), "{err}");
    // An omitted key is derived from the call, the turn and the file's
    // bytes: a retry replays the same revision, an edited file is a new one.
    std::fs::write(rig.worktree.join("keyless.md"), "one").unwrap();
    let keyless = json!({ "path": "keyless.md", "title": "Keyless", "note": "n" });
    let first = publish(&rig, &rig.token, keyless.clone()).await;
    let retry = publish(&rig, &rig.token, keyless.clone()).await;
    assert_eq!(first["artifactId"], retry["artifactId"]);
    assert_eq!(first["revision"], retry["revision"]);
    std::fs::write(rig.worktree.join("keyless.md"), "two").unwrap();
    let edited = publish(&rig, &rig.token, keyless).await;
    assert_eq!(first["artifactId"], edited["artifactId"]);
    assert_ne!(first["revision"], edited["revision"]);
    // An argument error names the required fields and an example.
    let err = tool(&rig, &rig.token, "artifact_publish", json!({ "title": "P" }))
        .await
        .unwrap_err();
    assert!(err.contains("artifact/invalid"), "{err}");
    assert!(err.contains("Usage of artifact_publish"), "{err}");
    assert!(err.contains("example:"), "{err}");
    std::fs::write(rig.worktree.join("p.md"), "x").unwrap();
    // Each chat publishes into its own item: the same title from the other
    // item's chat is a different artifact in another folder.
    let mine = publish(
        &rig,
        &rig.token,
        json!({ "path": "p.md", "title": "P", "note": "n", "idempotencyKey": "k" }),
    )
    .await;
    let theirs = publish(
        &rig,
        &rig.other_token,
        json!({ "path": "p.md", "title": "P", "note": "n", "idempotencyKey": "k" }),
    )
    .await;
    assert_ne!(mine["artifactId"], theirs["artifactId"]);
    let theirs_row = artifact(&rig, theirs["artifactId"].as_str().unwrap());
    assert_eq!(
        theirs_row.work_item_id.as_deref(),
        Some(rig.other_item.as_str())
    );
    assert!(theirs_row.folder.ends_with(&rig.other_item[..8]));
    // The lone chat (no item) cannot render-check either.
    let err = tool(
        &rig,
        &rig.lone_token,
        "artifact_render_check",
        json!({ "artifactId": mine["artifactId"] }),
    )
    .await
    .unwrap_err();
    assert!(err.contains("artifact/forbidden"), "{err}");
    // Unknown tokens are refused before any artifact work.
    let err = tool(&rig, "zat_forged", "artifact_get_plan", json!({}))
        .await
        .unwrap_err();
    assert!(err.contains("agent-tools/unauthenticated"), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn watch_artifacts_streams_the_space_s_artifacts() {
    let rig = rig().await;
    let mut stream = rig
        .client
        .subscribe(methods::WATCH_ARTIFACTS, json!({ "spaceId": SPACE }))
        .await
        .unwrap();
    let first: ArtifactsSnapshot = serde_json::from_value(stream.recv().await.unwrap()).unwrap();
    assert!(first.artifacts.is_empty());
    std::fs::write(rig.worktree.join("p.md"), "x").unwrap();
    let reply = publish(
        &rig,
        &rig.token,
        json!({ "path": "p.md", "title": "P", "note": "n", "pinAsPlan": true,
                "idempotencyKey": "k" }),
    )
    .await;
    let next = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let snapshot: ArtifactsSnapshot =
                serde_json::from_value(stream.recv().await.unwrap()).unwrap();
            if snapshot.plan_of(&rig.item).is_some() {
                return snapshot;
            }
        }
    })
    .await
    .expect("a frame with the pinned artifact");
    assert!(next.revision > first.revision);
    assert_eq!(
        next.plan_of(&rig.item).unwrap().id,
        reply["artifactId"].as_str().unwrap()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn publish_accepts_any_local_file_outside_the_deny_list() {
    let rig = rig().await;
    // A fake HOME with credential folders; the file lives outside every root.
    let home = rig.root.join("home");
    for dir in [
        ".ssh",
        ".aws",
        ".config/gh",
        "Library/Keychains",
        ".gnupg",
        ".docker",
    ] {
        std::fs::create_dir_all(home.join(dir)).unwrap();
    }
    rig.core.artifacts.set_home(Some(home.clone()));
    let elsewhere = rig.root.join("notes/outside.md");
    std::fs::create_dir_all(elsewhere.parent().unwrap()).unwrap();
    std::fs::write(&elsewhere, "# v1\n").unwrap();
    let args = |title: &str, key: &str| {
        json!({ "path": elsewhere.to_string_lossy(), "title": title, "note": "n",
                "idempotencyKey": key })
    };
    let first = publish(&rig, &rig.token, args("Outside", "k1")).await;
    assert_eq!(first["revision"], 1);
    let row = artifact(&rig, first["artifactId"].as_str().unwrap());
    assert!(
        row.stored_path
            .starts_with(item_folder(&rig).to_str().unwrap())
    );
    assert_eq!(std::fs::read_to_string(&row.stored_path).unwrap(), "# v1\n");
    std::fs::write(&elsewhere, "# v2\n").unwrap();
    let second = publish(&rig, &rig.token, args("Outside", "k2")).await;
    assert_eq!(second["artifactId"], first["artifactId"]);
    assert_eq!(second["revision"], 2);

    let denied = |path: &Path| {
        let args = json!({ "path": path.to_string_lossy(), "title": "X", "note": "n",
                           "idempotencyKey": "kd" });
        let rig = &rig;
        async move {
            tool(rig, &rig.token, "artifact_publish", args)
                .await
                .unwrap_err()
        }
    };
    for (rel, body) in [
        (".ssh/id_ed25519", "key"),
        (".aws/credentials", "k"),
        (".config/gh/hosts.yml", "t"),
        ("Library/Keychains/login.keychain", "k"),
        (".gnupg/pubring.kbx", "k"),
        (".docker/config.json", "{}"),
        (".netrc", "machine"),
    ] {
        let file = home.join(rel);
        std::fs::write(&file, body).unwrap();
        let err = denied(&file).await;
        assert!(err.contains("artifact/denied"), "{rel}: {err}");
    }
    // A symlink from an innocent place into the deny-list is judged by its target.
    let link = rig.root.join("notes/innocent.md");
    std::os::unix::fs::symlink(home.join(".ssh/id_ed25519"), &link).unwrap();
    let err = denied(&link).await;
    assert!(
        err.contains("artifact/denied") && err.contains(".ssh"),
        "{err}"
    );
    // .env files.
    for name in [".env", ".env.production"] {
        let file = rig.root.join("notes").join(name);
        std::fs::write(&file, "K=v").unwrap();
        let err = denied(&file).await;
        assert!(err.contains("artifact/denied"), "{name}: {err}");
    }
    // Oversize.
    let big = rig.root.join("notes/big.md");
    let handle = std::fs::File::create(&big).unwrap();
    handle.set_len(11 * 1024 * 1024).unwrap();
    let err = denied(&big).await;
    assert!(err.contains("artifact/denied"), "{err}");
    // Non-regular (fifo).
    let fifo = rig.root.join("notes/pipe.md");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let err = denied(&fifo).await;
    assert!(
        err.contains("artifact/denied") && err.contains("regular"),
        "{err}"
    );
}

// ── Artifacts phase 3: plan questions → Required Actions, drift ─────────────

use mast_engine::artifact_questions::{ArtifactQuestionSync, question_key, rollup_key};
use mast_proto::UserActionRequestView;

fn requests(rig: &Rig, artifact_id: &str) -> Vec<UserActionRequestView> {
    let prefix = format!("artq:{artifact_id}:");
    mast_engine::work_outline::WorkOutlineService::new(rig.core.workspace.clone())
        .snapshot(SPACE)
        .user_action_requests
        .into_iter()
        .filter(|r| {
            r.dedupe_key
                .as_deref()
                .is_some_and(|k| k.starts_with(&prefix) || k == format!("artplan:{artifact_id}"))
        })
        .collect()
}

fn open_texts(rig: &Rig, artifact_id: &str) -> Vec<String> {
    let mut out: Vec<String> = requests(rig, artifact_id)
        .into_iter()
        .filter(|r| r.is_open())
        .map(|r| r.text)
        .collect();
    out.sort();
    out
}

const PLAN_V1: &str = "# Plan\n\n\
> [!question] Q-1 · Merge by MPN?\n> blocking: true\n> blocks: ENG-1\n\n\
> [!question] Q-2 · Which timezone?\n> status: open\n\n\
> [!question] Q-3 · Reel labels?\n";

/// Run with MAST_ARTIFACT_SYNC_BENCH=1 and --ignored --nocapture. The loop
/// emits one line per pass including changed row kinds and elapsed time.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "artifact reconciliation load measurement"]
async fn artifact_sync_load_bench() {
    mast_engine::artifact_questions::BENCH_DIAGNOSTICS.store(true, std::sync::atomic::Ordering::Relaxed);
    let rig = rig().await;
    let id = publish_plan(&rig, PLAN_V1, "bench-seed").await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(mast_rpc::serve_ws_listener(listener, rig.core.rpc_service()));
    let seed = artifact(&rig, &id);
    for index in 0..300 {
        let mut row = seed.clone();
        row.id = format!("bench-artifact-{index}");
        row.title = format!("Bench plan {index}");
        row.pinned_as_plan = false;
        row.comments = (0..10).map(|n| mast_proto::artifacts::ArtifactComment {
            id: format!("C-{n}"), text: format!("Comment {n}"), ..Default::default()
        }).collect();
        rig.core.workspace.put_artifact(&row).unwrap();
    }
    eprintln!("artifact-sync-bench PHASE=settle");
    tokio::time::sleep(Duration::from_secs(30)).await;
    eprintln!("artifact-sync-bench PHASE=idle");
    tokio::time::sleep(Duration::from_secs(30)).await;
    let cpu_ticks = || {
        let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
        let fields: Vec<_> = stat.rsplit_once(')').unwrap().1.split_whitespace().collect();
        fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap()
    };
    use mast_engine::artifact_questions::{BENCH_BROAD_TRIGGER, BENCH_CHAT_KIND_TRIGGER, BENCH_PASS_COUNT};
    // broad = the original outline-kinds trigger; chat_kind = ae0fd4a69
    // (whole chats kind); fingerprint = the chat fingerprint trigger.
    for (mode, offset) in [("broad", 0), ("chat_kind", 30), ("fingerprint", 60)] {
      let broad = mode == "broad";
      BENCH_BROAD_TRIGGER.store(broad, std::sync::atomic::Ordering::Relaxed);
      BENCH_CHAT_KIND_TRIGGER.store(mode == "chat_kind", std::sync::atomic::Ordering::Relaxed);
      eprintln!("artifact-sync-bench PHASE=friction+messages mode={mode}");
      let passes_before = BENCH_PASS_COUNT.load(std::sync::atomic::Ordering::Relaxed);
      let cpu_before = cpu_ticks();
      let friction_started = std::time::Instant::now();
      let mut list_ms = Vec::new();
      let mut watch_ms = Vec::new();
      for n in offset..offset + 30 {
        let report: mast_proto::FrictionReport = serde_json::from_value(json!({
            "id": format!("bench-friction-{n}"), "kind": "bug", "summary": "benchmark",
            "whatHappened": "synthetic friction", "workaround": null, "suggestion": null,
            "approval": null, "severity": null, "links": [],
            "provenance": {"chatId": CHAT, "harness": "mock", "model": null,
                "spaceId": SPACE, "workItemId": null, "branch": null,
                "createdAt": n, "source": "agent"},
            "fingerprint": format!("bench-{n}"), "occurrences": 1,
            "lastSeen": n, "status": "open"
        })).unwrap();
        rig.core.workspace.record_friction(report).unwrap();
        if n - offset < 20 {
            let mast = Arc::new(mast_mcp::Mast::new(url.clone(), Some(rig.token.clone())));
            let tools = mast_mcp::Tools::new(mast.clone());
            let started = std::time::Instant::now();
            let reply = tokio::time::timeout(Duration::from_secs(15), mast_mcp::benchmark_handle_request(&tools, json!(1), "tools/list", json!({}))).await.unwrap();
            assert!(reply.get("result").is_some(), "tools/list: {reply}");
            list_ms.push(started.elapsed().as_millis());
            let started = std::time::Instant::now();
            tokio::time::timeout(Duration::from_secs(15), mast.chats()).await.unwrap().unwrap();
            watch_ms.push(started.elapsed().as_millis());
        }
        // Two persisted agent messages (preview + seen marker) per second.
        for half in 0..2i64 {
            rig.core.workspace.note_message(CHAT, &format!("bench agent message {n}.{half}"));
            rig.core.workspace
                .mark_chat_seen(CHAT, chrono::Utc::now() + chrono::Duration::milliseconds(n * 2 + half))
                .unwrap();
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
      }
      list_ms.sort_unstable();
      watch_ms.sort_unstable();
      eprintln!("artifact-sync-bench mcp_in_process mode={mode} samples={} list_median_ms={} list_p95_ms={} watch_median_ms={} watch_p95_ms={}", list_ms.len(), list_ms[10], list_ms[18], watch_ms[10], watch_ms[18]);
      eprintln!("artifact-sync-bench PHASE=done mode={mode} passes={} cpu_ticks={} wall_ms={}", BENCH_PASS_COUNT.load(std::sync::atomic::Ordering::Relaxed) - passes_before, cpu_ticks() - cpu_before, friction_started.elapsed().as_millis());
      tokio::time::sleep(Duration::from_secs(5)).await;
    }
    server.abort();
}

async fn publish_plan(rig: &Rig, body: &str, key: &str) -> String {
    std::fs::write(rig.worktree.join("plan.md"), body).unwrap();
    let reply = publish(
        rig,
        &rig.token,
        json!({ "path": "plan.md", "title": "Receiving plan", "role": "plan", "note": key,
                "pinAsPlan": true, "idempotencyKey": key }),
    )
    .await;
    reply["artifactId"].as_str().unwrap().to_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn codespace_approval_keeps_exact_scope_when_it_links_the_item_plan() {
    let rig = rig().await;
    let id = publish_plan(&rig, "# Plan\n\nReady.", "codespace-plan").await;
    rig.core
        .workspace
        .set_chat_config(
            CHAT,
            &mast_proto::ChatConfig {
                harness: HarnessId::Mock,
                model: None,
                reasoning: None,
                model_options: Default::default(),
                sandbox: mast_proto::SandboxLevel::WorkspaceWrite,
                auto_approve: false,
                approval_rules: false,
            },
        )
        .unwrap();

    let launcher_dir = rig.store_root.join("codespace-launchers");
    std::fs::create_dir(&launcher_dir).unwrap();
    let launcher = launcher_dir.join("fixture-adapter");
    let playbook = launcher_dir.join("playbook.md");
    // Request and status only need to read these files. No adapter is run.
    std::fs::write(&launcher, "fixture adapter").unwrap();
    std::fs::write(&playbook, "fixture worker instructions").unwrap();
    std::fs::write(
        launcher_dir.join(format!("{SPACE}.json")),
        json!({
            "executable": launcher,
            "workingDirectory": launcher_dir,
            "workerSources": [{ "path": playbook }]
        })
        .to_string(),
    )
    .unwrap();

    let scope = format!("Implement the approved [item plan](mast-artifact:{id}).");
    let args = |mode: &str| {
        json!({
            "action": "launch", "mode": mode, "scope": scope, "idempotencyKey": "first-launch"
        })
    };
    let native = mast_proto::agent::agent_tools::tools::CODESPACE_TASK;
    let first = tool(&rig, &rig.token, native, args("requestApproval"))
        .await
        .unwrap();
    let card_id = first["userActionRequestId"].as_str().unwrap();
    let status = tool(&rig, &rig.token, native, args("status")).await.unwrap();
    let digest = status["operationId"].as_str().unwrap();
    let expected_key = format!("codespace-{digest}");
    let expected_info = format!("Work item: Receiving flow: v2 ({})\n\n{scope}", rig.item);
    let outline = mast_engine::work_outline::WorkOutlineService::new(rig.core.workspace.clone());
    let assert_exact_card = || {
        let snapshot = outline.snapshot(SPACE);
        let card = snapshot
            .user_action_requests
            .iter()
            .find(|request| request.id == card_id)
            .unwrap();
        assert!(card.is_open());
        assert_eq!(card.chat_id, CHAT);
        assert_eq!(card.work_item_id, rig.item);
        assert_eq!(card.kind, Some(mast_proto::UserActionKind::Approve));
        assert_eq!(card.text, "Approve launching a Codespace worker with this scope");
        assert_eq!(card.dedupe_key.as_deref(), Some(expected_key.as_str()));
        assert_eq!(card.info.as_deref(), Some(expected_info.as_str()));
    };
    assert_exact_card();
    publish_plan(&rig, "# Plan\n\nUpdated.", "codespace-plan-v2").await;
    ArtifactQuestionSync::new(rig.core.artifacts.clone()).reconcile(&id);
    assert_exact_card();
    let retry = tool(&rig, &rig.token, native, args("requestApproval"))
        .await
        .unwrap();
    assert_eq!(retry["userActionRequestId"].as_str(), Some(card_id));
}

#[tokio::test(flavor = "multi_thread")]
async fn plan_approval_tracks_artifact_revision_in_place() {
    let rig = rig().await;
    let id = publish_plan(&rig, "# Plan\n\nReady.", "approval-v1").await;
    let create = |key: &str| json!({"request":"Approve plan", "kind":"approve", "dedupeKey":key,
        "links":[{"label":"Plan", "target":{"type":"artifact", "id":id}}]});
    let first = tool(&rig, &rig.token, "work_outline_create_user_action_request", create("first")).await.unwrap();
    let request_id = first["userActionRequestId"].as_str().unwrap().to_owned();
    tool(&rig, &rig.token, "work_outline_create_user_action_request", json!({"request":"Approve plan after security review", "kind":"approve", "dedupeKey":"revised",
        "links":[{"label":"Plan", "target":{"type":"artifact", "id":id}}]})).await.unwrap();
    publish_plan(&rig, "# Plan\n\nRevised.", "approval-v2").await;
    let sync = ArtifactQuestionSync::new(rig.core.artifacts.clone());
    sync.reconcile(&id);
    let requests = mast_engine::work_outline::WorkOutlineService::new(rig.core.workspace.clone()).snapshot(SPACE).user_action_requests;
    let card = requests.iter().find(|r| r.id == request_id).unwrap();
    assert!(card.is_open());
    assert_eq!(card.text, "Approve plan after security review");
    assert!(card.info.as_deref().unwrap().contains("Plan revision: 2"));
    let repeated = tool(&rig, &rig.token, "work_outline_create_user_action_request", create("different-key")).await.unwrap();
    assert_eq!(repeated["userActionRequestId"], request_id);
    assert_eq!(requests.iter().filter(|r| r.is_open() && r.dedupe_key.as_deref() == Some(format!("artplan:{id}").as_str())).count(), 1);
    tool(&rig, &rig.token, "work_outline_resolve_user_action_request", json!({"userActionRequestId":request_id, "resolution":"Approved"})).await.unwrap();
    publish_plan(&rig, "# Plan\n\n> [!question] Q-1 · A new decision?\n", "approval-v3").await;
    sync.reconcile(&id);
    let requests = mast_engine::work_outline::WorkOutlineService::new(rig.core.workspace.clone()).snapshot(SPACE).user_action_requests;
    let approvals: Vec<_> = requests.iter().filter(|r| r.is_open() && r.dedupe_key.as_deref() == Some(format!("artplan:{id}").as_str())).collect();
    assert_eq!(approvals.len(), 1);
    assert_ne!(approvals[0].id, request_id);
    assert!(approvals[0].info.as_deref().unwrap().contains("Plan revision: 3"));
    assert!(!requests.iter().any(|r| r.is_open() && r.dedupe_key.as_deref().is_some_and(|key| key.starts_with(&format!("artq:{id}:")))));
}

#[tokio::test(flavor = "multi_thread")]
async fn legacy_plan_approval_is_adopted_without_replacing_the_card() {
    let rig = rig().await;
    let id = publish_plan(&rig, "# Plan\n\nReady.", "legacy-approval-plan").await;
    let outline = mast_engine::work_outline::WorkOutlineService::new(rig.core.workspace.clone());
    let item = artifact(&rig, &id).work_item_id.unwrap();
    let params = mast_proto::CreateUserActionRequestParams {
        work_item_id: item, origin: mast_proto::UserActionRequestOrigin { kind: mast_proto::UserActionOriginKind::Chat, chat_id: CHAT.into(), message_id: None, tool_call_id: None },
        text: "Approve plan".into(), info: Some(format!("[Plan](mast-artifact:{id})")), dedupe_key: Some("approval-revision-1".into()),
        operation_id: "legacy-plan-card".into(), options: vec![], links: vec![], facts: vec![],
        kind: Some(mast_proto::UserActionKind::Approve), priority: None,
    };
    let reply = outline.mutate_as(&mast_proto::WorkOutlineMutation::CreateUserActionRequest(params), &outline.system_actor()).unwrap();
    let request_id = reply.user_action_request_id.unwrap();
    ArtifactQuestionSync::new(rig.core.artifacts.clone()).reconcile(&id);
    let requests = outline.snapshot(SPACE).user_action_requests;
    let card = requests.iter().find(|r| r.id == request_id).unwrap();
    assert!(card.is_open());
    assert_eq!(card.dedupe_key.as_deref(), Some(format!("artplan:{id}").as_str()));
    assert!(card.info.as_deref().unwrap().contains("Plan revision: 1"));
}

#[tokio::test(flavor = "multi_thread")]
async fn upgrade_preserves_open_legacy_question_cards_without_duplicates() {
    let rig = rig().await;
    let id = mast_proto::artifacts::artifact_id(SPACE, Some(&rig.item), None, "Receiving plan", Some("plan"));
    for (key, text, info, op) in [
        (question_key(&id, "Q-1"), "Q-1: Merge by MPN?", "", "upgrade-q1"),
        (rollup_key(&id), "2 open questions", "Q-2: Which timezone?\nQ-3: Reel labels?", "upgrade-rollup"),
    ] {
        outline(&rig.client, json!({"op":"createUserActionRequest", "workItemId":rig.item,
            "origin":{"kind":"chat", "chatId":CHAT}, "text":text, "info":info,
            "dedupeKey":key, "operationId":op})).await;
    }
    assert_eq!(publish_plan(&rig, PLAN_V1, "upgrade-plan").await, id);
    let sync = ArtifactQuestionSync::new(rig.core.artifacts.clone());
    sync.reconcile(&id);
    let cards = requests(&rig, &id);
    assert_eq!(cards.iter().filter(|r| r.is_open()).count(), 2);
    assert!(!cards.iter().any(|r| r.is_open() && r.dedupe_key.as_deref() == Some(format!("artplan:{id}").as_str())));
}

#[tokio::test(flavor = "multi_thread")]
async fn resolved_legacy_plan_approval_is_not_recreated_on_upgrade() {
    let rig = rig().await;
    let id = mast_proto::artifacts::artifact_id(SPACE, Some(&rig.item), None, "Receiving plan", Some("plan"));
    let created = outline(&rig.client, json!({"op":"createUserActionRequest", "workItemId":rig.item,
        "origin":{"kind":"chat", "chatId":CHAT}, "text":"Approve plan", "info":format!("[Plan](mast-artifact:{id})"),
        "dedupeKey":"legacy-approval", "operationId":"upgrade-approval"})).await;
    outline(&rig.client, json!({"op":"resolveUserActionRequest", "userActionRequestId":created["userActionRequestId"],
        "note":"Approved", "operationId":"upgrade-approval-resolve"})).await;
    publish_plan(&rig, PLAN_V1, "upgrade-legacy-plan").await;
    let sync = ArtifactQuestionSync::new(rig.core.artifacts.clone());
    sync.reconcile(&id);
    assert!(open_texts(&rig, &id).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn explicit_plan_request_retry_after_resolution_returns_the_original_card() {
    let rig = rig().await;
    let id = publish_plan(&rig, "# Plan\n\nReady.", "retry-plan").await;
    let args = json!({"request":"Approve plan", "kind":"approve", "dedupeKey":"approval", "idempotencyKey":"approval-once",
        "links":[{"label":"Plan", "target":{"type":"artifact", "id":id}}]});
    let first = tool(&rig, &rig.token, "work_outline_create_user_action_request", args.clone()).await.unwrap();
    tool(&rig, &rig.token, "work_outline_resolve_user_action_request", json!({"requestId":first["userActionRequestId"]})).await.unwrap();
    let retry = tool(&rig, &rig.token, "work_outline_create_user_action_request", args.clone()).await.unwrap();
    assert_eq!(retry["userActionRequestId"], first["userActionRequestId"]);
    assert!(open_texts(&rig, &id).is_empty());
    publish_plan(&rig, "# Plan\n\n> [!question] Q-1 · New decision?\n", "retry-plan-v2").await;
    ArtifactQuestionSync::new(rig.core.artifacts.clone()).reconcile(&id);
    let new_id = requests(&rig, &id).into_iter().find(|r| r.is_open()).unwrap().id;
    let retry = tool(&rig, &rig.token, "work_outline_create_user_action_request", args).await.unwrap();
    assert_eq!(retry["userActionRequestId"], first["userActionRequestId"]);
    let open: Vec<_> = requests(&rig, &id).into_iter().filter(|r| r.is_open()).collect();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].id, new_id);
}

#[tokio::test(flavor = "multi_thread")]
async fn plan_questions_share_one_card_across_revisions() {
    let rig = rig().await;
    let sync = ArtifactQuestionSync::new(rig.core.artifacts.clone());
    let id = publish_plan(&rig, PLAN_V1, "v1").await;
    sync.reconcile(&id);
    let all = requests(&rig, &id);
    assert_eq!(all.len(), 1);
    let card = &all[0];
    assert_eq!(card.text, "3 open questions in Receiving plan");
    assert_eq!(card.chat_id, CHAT);
    let detail = card.info.as_deref().unwrap();
    for question in ["Merge by MPN?", "Which timezone?", "Reel labels?"] {
        assert!(detail.contains(question));
    }
    let request_id = card.id.clone();
    let revision = format!("{PLAN_V1}\n> [!question] Q-4 · Pallet size?\n");
    outline(&rig.client, json!({"op":"assignChatToWorkItem", "chatId":OTHER_CHAT, "workItemId":rig.item, "operationId":"assign-plan-owner"})).await;
    std::fs::write(rig.worktree.join("plan.md"), &revision).unwrap();
    let republished = publish(&rig, &rig.other_token, json!({"path":"plan.md", "title":"Receiving plan", "role":"plan", "pinAsPlan":true, "idempotencyKey":"v2"})).await;
    assert_eq!(republished["artifactId"], id);
    sync.reconcile(&id);
    let revised = requests(&rig, &id);
    assert_eq!(revised.len(), 1);
    assert_eq!(revised[0].id, request_id);
    assert_eq!(revised[0].chat_id, OTHER_CHAT);
    assert_eq!(revised[0].text, "4 open questions in Receiving plan");
    assert!(revised[0].info.as_deref().unwrap().contains("Pallet size?"));
    assert!(revised[0].info.as_deref().unwrap().contains("Plan revision: 2"));
    publish_plan(&rig, "# Plan\n\nAll settled.\n", "v3").await;
    sync.reconcile(&id);
    assert!(open_texts(&rig, &id).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn plan_card_reply_does_not_answer_individual_questions() {
    let rig = rig().await;
    let sync = ArtifactQuestionSync::new(rig.core.artifacts.clone());
    let id = publish_plan(&rig, PLAN_V1, "v1").await;
    sync.reconcile(&id);
    let card = requests(&rig, &id).into_iter().find(|r| r.is_open()).unwrap();
    outline(&rig.client, json!({"op":"resolveUserActionRequest", "userActionRequestId":card.id,
        "note":"Please reconsider the options", "operationId":"plan-card-reply"})).await;
    sync.reconcile(&id);
    assert!(artifact(&rig, &id).answers.is_empty());
    assert!(open_texts(&rig, &id).is_empty());
    assert_eq!(sync.reconcile(&id), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn answered_plan_question_reopens_after_a_resolved_revision() {
    let rig = rig().await;
    let sync = ArtifactQuestionSync::new(rig.core.artifacts.clone());
    let question = "# Plan\n\n> [!question] Q-1 · Choose a timezone?\n";
    let id = publish_plan(&rig, question, "reopen-v1").await;
    sync.reconcile(&id);
    rig.client.call(methods::ARTIFACT_ANSWER_QUESTION,
        json!({"artifactId":id, "questionId":"Q-1", "answer":"UTC"})).await.unwrap();
    sync.reconcile(&id);
    assert!(open_texts(&rig, &id).is_empty());
    publish_plan(&rig, "# Plan\n\n> [!question] Q-1 · Choose a timezone?\n> status: resolved\n> decision: UTC\n", "reopen-v2").await;
    publish_plan(&rig, question, "reopen-v3").await;
    sync.reconcile(&id);
    assert_eq!(open_texts(&rig, &id), ["1 open question in Receiving plan"]);
    let plan = tool(&rig, &rig.token, "artifact_get_plan", json!({})).await.unwrap();
    assert_eq!(plan["answeredQuestions"], json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn answering_in_the_card_resolves_the_action_and_reaches_the_agent() {
    let rig = rig().await;
    let sync = ArtifactQuestionSync::new(rig.core.artifacts.clone());
    let id = publish_plan(&rig, PLAN_V1, "v1").await;
    sync.reconcile(&id);

    rig.client
        .call(
            methods::ARTIFACT_ANSWER_QUESTION,
            json!({ "artifactId": id, "questionId": "q-1", "answer": "  By MPN  " }),
        )
        .await
        .unwrap();
    // The RPC reconciles immediately on the owning device.
    let row = artifact(&rig, &id);
    assert_eq!(row.answers.len(), 1);
    assert_eq!(row.answers[0].id, "Q-1");
    assert_eq!(row.answers[0].answer, "By MPN");
    assert_eq!(row.answers[0].revision, 1);
    assert_eq!(
        open_texts(&rig, &id),
        ["2 open questions in Receiving plan"]
    );

    // Answering a rolled-up question shrinks the roll-up.
    rig.client
        .call(
            methods::ARTIFACT_ANSWER_QUESTION,
            json!({ "artifactId": id, "questionId": "Q-2", "answer": "UTC" }),
        )
        .await
        .unwrap();
    assert_eq!(open_texts(&rig, &id), ["1 open question in Receiving plan"]);
    // Bad input is refused.
    for params in [
        json!({ "artifactId": id, "questionId": "nope", "answer": "x" }),
        json!({ "artifactId": id, "questionId": "Q-3", "answer": "   " }),
    ] {
        assert!(
            rig.client
                .call(methods::ARTIFACT_ANSWER_QUESTION, params)
                .await
                .is_err()
        );
    }

    // The agent sees the answers through artifact_get_plan.
    let plan = tool(&rig, &rig.token, "artifact_get_plan", json!({}))
        .await
        .unwrap();
    let answered = plan["answeredQuestions"].as_array().unwrap();
    assert_eq!(answered.len(), 2);
    assert_eq!(answered[0]["id"], "Q-1");
    assert_eq!(answered[0]["answer"], "By MPN");
}

#[tokio::test(flavor = "multi_thread")]
async fn resolving_the_action_marks_the_question_answered() {
    let rig = rig().await;
    let sync = ArtifactQuestionSync::new(rig.core.artifacts.clone());
    let id = publish_plan(&rig, PLAN_V1, "v1").await;
    sync.reconcile(&id);
    for (key, text, info, op) in [
        (question_key(&id, "Q-1"), "Q-1: Merge by MPN?", "", "legacy-q1"),
        (rollup_key(&id), "2 open questions", "Q-2: Which timezone?\nQ-3: Reel labels?", "legacy-rollup"),
    ] {
        outline(&rig.client, json!({"op":"createUserActionRequest", "workItemId":rig.item,
            "origin":{"kind":"chat", "chatId":CHAT}, "text":text, "info":info,
            "dedupeKey":key, "operationId":op})).await;
    }
    sync.reconcile(&id);
    let all = requests(&rig, &id);
    let blocking = all.iter().find(|r| r.dedupe_key.as_deref() == Some(question_key(&id, "Q-1").as_str())).unwrap();
    let rollup = all.iter().find(|r| r.dedupe_key.as_deref() == Some(rollup_key(&id).as_str())).unwrap();
    assert!(blocking.is_open() && rollup.is_open());

    outline(
        &rig.client,
        json!({ "op": "resolveUserActionRequest", "userActionRequestId": blocking.id,
                "note": "Merge by MPN", "operationId": "op-resolve-q1" }),
    )
    .await;
    sync.reconcile(&id);
    let row = artifact(&rig, &id);
    assert_eq!(row.answer_of("Q-1").unwrap().answer, "Merge by MPN");
    assert_eq!(
        row.answer_of("Q-1").unwrap().by.kind,
        mast_proto::WorkOutlineActorKind::User
    );
    assert_eq!(
        open_texts(&rig, &id),
        ["2 open questions"]
    );

    // Resolving the roll-up (no note) answers every question it listed.
    outline(
        &rig.client,
        json!({ "op": "resolveUserActionRequest", "userActionRequestId": rollup.id,
                "operationId": "op-resolve-rollup" }),
    )
    .await;
    sync.reconcile(&id);
    let row = artifact(&rig, &id);
    assert_eq!(row.answers.len(), 3);
    assert_eq!(
        row.answer_of("Q-2").unwrap().answer,
        "Resolved in Required Actions"
    );
    assert!(open_texts(&rig, &id).is_empty());
    // Nothing is raised again for answered questions.
    assert_eq!(sync.reconcile(&id), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn drift_counts_commits_on_the_chat_branch_after_the_latest_revision() {
    let rig = rig().await;
    // Make the repository's own history older than the revision.
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    let id = publish_plan(&rig, "# Plan\n", "v1").await;
    let drift = |rig: &Rig, id: &str| rig.core.artifacts.drift(id).unwrap();
    assert_eq!(drift(&rig, &id).commits_since, 0);
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    std::fs::write(rig.worktree.join("code.rs"), "fn main() {}\n").unwrap();
    git(&rig.worktree, &["add", "code.rs"]);
    git(&rig.worktree, &["commit", "-q", "-m", "work"]);
    let after = drift(&rig, &id);
    assert_eq!(after.commits_since, 1);
    assert_eq!(after.branch.as_deref(), Some("agent"));
    assert!(after.latest_commit_at.unwrap() >= after.since);
}

// ── Artifacts phase 5 F: picking an option ──────────────────────────────────

async fn publish_options(rig: &Rig, question: &str, key: &str) -> String {
    let dir = rig.worktree.join("opts");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.fragment.html"), "<p>A</p>").unwrap();
    std::fs::write(dir.join("b.fragment.html"), "<p>B</p>").unwrap();
    std::fs::write(
        dir.join("layouts.options.json"),
        format!(
            r#"{{"title":"Layouts","question":"{question}","options":[
            {{"id":"A","label":"Dense","path":"a.fragment.html"}},
            {{"id":"B","label":"Grouped","path":"b.fragment.html"}}]}}"#
        ),
    )
    .unwrap();
    let reply = publish(
        rig,
        &rig.token,
        json!({ "path": dir.join("layouts.options.json").to_string_lossy(), "title": "Layouts",
                "kind": "options", "role": "comparison", "note": key, "idempotencyKey": key }),
    )
    .await;
    reply["artifactId"].as_str().unwrap().to_owned()
}

async fn pick(rig: &Rig, id: &str, option: Option<&str>, label: &str, note: Option<&str>) -> Value {
    rig.client
        .call(
            methods::ARTIFACT_PICK_OPTION,
            json!({ "artifactId": id, "optionId": option, "label": label, "note": note }),
        )
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn picking_an_option_is_stored_changed_cleared_and_seen_by_get_plan() {
    let rig = rig().await;
    let id = publish_options(&rig, "just a sentence", "o1").await;
    assert!(artifact(&rig, &id).picked.is_none());
    let plan = tool(&rig, &rig.token, "artifact_get_plan", json!({}))
        .await
        .unwrap();
    assert_eq!(plan["pickedOptions"], json!([]));

    pick(
        &rig,
        &id,
        Some("B"),
        "Grouped",
        Some("  keep the PO header  "),
    )
    .await;
    let picked = artifact(&rig, &id).picked.unwrap();
    assert_eq!(picked.option_id, "B");
    assert_eq!(picked.label, "Grouped");
    assert_eq!(picked.note.as_deref(), Some("keep the PO header"));
    assert_eq!(picked.revision, 1);
    // Files and revisions are untouched.
    assert_eq!(artifact(&rig, &id).current_revision, 1);

    // artifact_get_plan reports it, with or without a pinned plan.
    let plan = tool(&rig, &rig.token, "artifact_get_plan", json!({}))
        .await
        .unwrap();
    assert!(plan["artifactId"].is_null());
    let picks = plan["pickedOptions"].as_array().unwrap();
    assert_eq!(picks.len(), 1);
    assert_eq!(picks[0]["artifactId"], id.as_str());
    assert_eq!(picks[0]["optionId"], "B");
    assert_eq!(picks[0]["note"], "keep the PO header");
    publish_plan(&rig, "# Plan\n", "pv1").await;
    let plan = tool(&rig, &rig.token, "artifact_get_plan", json!({}))
        .await
        .unwrap();
    assert_eq!(plan["pickedOptions"][0]["label"], "Grouped");
    // Another item's agent sees nothing.
    let other = tool(&rig, &rig.other_token, "artifact_get_plan", json!({}))
        .await
        .unwrap();
    assert_eq!(other["pickedOptions"], json!([]));

    // Changing the pick replaces it.
    pick(&rig, &id, Some("A"), "Dense", None).await;
    let picked = artifact(&rig, &id).picked.unwrap();
    assert_eq!((picked.option_id.as_str(), picked.note), ("A", None));
    // A new revision of the options keeps the pick on the row.
    std::fs::write(rig.worktree.join("opts/a.fragment.html"), "<p>A2</p>").unwrap();
    let again = publish_options(&rig, "just a sentence", "o2").await;
    assert_eq!(again, id);
    assert_eq!(artifact(&rig, &id).picked.unwrap().option_id, "A");

    // Un-pick.
    let reply = pick(&rig, &id, None, "", None).await;
    assert!(reply["picked"].is_null());
    assert!(artifact(&rig, &id).picked.is_none());
    let plan = tool(&rig, &rig.token, "artifact_get_plan", json!({}))
        .await
        .unwrap();
    assert_eq!(plan["pickedOptions"], json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn picking_refuses_non_options_artifacts_and_unknown_ids() {
    let rig = rig().await;
    let plan = publish_plan(&rig, "# Plan\n", "pv1").await;
    for params in [
        json!({ "artifactId": plan, "optionId": "A", "label": "x" }),
        json!({ "artifactId": "nope", "optionId": "A", "label": "x" }),
    ] {
        assert!(
            rig.client
                .call(methods::ARTIFACT_PICK_OPTION, params)
                .await
                .is_err()
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn picking_resolves_the_linked_question_and_artopt_requests() {
    let rig = rig().await;
    let sync = ArtifactQuestionSync::new(rig.core.artifacts.clone());
    let plan = publish_plan(&rig, PLAN_V1, "v1").await;
    sync.reconcile(&plan);
    assert_eq!(open_texts(&rig, &plan), ["3 open questions in Receiving plan"]);
    let id = publish_options(&rig, "Q-1", "o1").await;
    // An agent-raised request about the choice itself.
    outline(
        &rig.client,
        json!({ "op": "createUserActionRequest", "workItemId": rig.item,
                "origin": { "kind": "chat", "chatId": CHAT },
                "text": "Pick a layout", "dedupeKey": format!("artopt:{id}"),
                "operationId": "op-artopt" }),
    )
    .await;
    let outline_open = || {
        mast_engine::work_outline::WorkOutlineService::new(rig.core.workspace.clone())
            .snapshot(SPACE)
            .user_action_requests
            .into_iter()
            .filter(|r| r.is_open())
            .map(|r| r.text)
            .collect::<Vec<_>>()
    };
    assert!(outline_open().contains(&"Pick a layout".to_owned()));

    pick(&rig, &id, Some("A"), "Dense", None).await;
    assert!(!outline_open().contains(&"Pick a layout".to_owned()));
    assert_eq!(open_texts(&rig, &plan), ["2 open questions in Receiving plan"]);
    let answer = artifact(&rig, &plan).answer_of("Q-1").unwrap().clone();
    assert_eq!(answer.answer, "Picked option A: Dense");

    // Changing the pick rewrites the answer; clearing it removes it.
    pick(&rig, &id, Some("B"), "Grouped", None).await;
    assert_eq!(
        artifact(&rig, &plan).answer_of("Q-1").unwrap().answer,
        "Picked option B: Grouped"
    );
    pick(&rig, &id, None, "", None).await;
    // The question is open again on the card; its Required Action comes
    // back with the plan's next revision (create ids are per revision).
    assert!(artifact(&rig, &plan).answer_of("Q-1").is_none());
}

// ── phase 4: comments on HTML and Mermaid artifacts ────────────────────────

async fn publish_html(rig: &Rig, body: &str, key: &str) -> String {
    std::fs::write(rig.worktree.join("flow.fragment.html"), body).unwrap();
    let reply = publish(
        rig,
        &rig.token,
        json!({ "path": "flow.fragment.html", "title": "Flow", "role": "plan", "note": key,
                "pinAsPlan": true, "idempotencyKey": key }),
    )
    .await;
    reply["artifactId"].as_str().unwrap().to_owned()
}

async fn add_comment(
    rig: &Rig,
    id: &str,
    anchor: Value,
    quote: &str,
    text: &str,
) -> Result<Value, String> {
    rig.client
        .call(
            methods::ARTIFACT_ADD_COMMENT,
            json!({ "artifactId": id, "anchor": anchor, "quote": quote, "text": text }),
        )
        .await
        .map_err(|e| e.to_string())
}

const FLOW_V1: &str = "<h2 id=\"intake\">Receiving</h2><p>Scan the pallet label first.</p>";

#[tokio::test(flavor = "multi_thread")]
async fn comments_add_list_resolve_and_reopen() {
    let rig = rig().await;
    let id = publish_html(&rig, FLOW_V1, "v1").await;
    let reply = add_comment(
        &rig,
        &id,
        json!({ "id": "intake", "exact": "Receiving" }),
        "",
        "  Rename this  ",
    )
    .await
    .unwrap();
    assert_eq!(reply["comment"]["id"], "C-1");
    assert_eq!(reply["comment"]["text"], "Rename this");
    assert_eq!(reply["comment"]["quote"], "Receiving");
    assert_eq!(reply["comment"]["revision"], 1);
    let second = add_comment(
        &rig,
        &id,
        json!({ "exact": "pallet label" }),
        "pallet label",
        "Which label?",
    )
    .await
    .unwrap();
    assert_eq!(second["comment"]["id"], "C-2");
    assert_eq!(artifact(&rig, &id).comments.len(), 2);

    rig.client
        .call(
            methods::ARTIFACT_RESOLVE_COMMENT,
            json!({ "artifactId": id, "commentId": "c-1", "resolved": true }),
        )
        .await
        .unwrap();
    let row = artifact(&rig, &id);
    assert!(!row.comments[0].is_open());
    assert_eq!(row.comments[0].resolved_by.as_deref(), Some("user"));
    assert!(row.comments[0].resolved_at.is_some());
    assert_eq!(row.current_revision, 1, "comments never add revisions");

    rig.client
        .call(
            methods::ARTIFACT_RESOLVE_COMMENT,
            json!({ "artifactId": id, "commentId": "C-1", "resolved": false }),
        )
        .await
        .unwrap();
    let row = artifact(&rig, &id);
    assert!(row.comments[0].is_open());
    assert!(row.comments[0].resolved_at.is_none() && row.comments[0].resolved_by.is_none());

    let missing = rig
        .client
        .call(
            methods::ARTIFACT_RESOLVE_COMMENT,
            json!({ "artifactId": id, "commentId": "C-9", "resolved": true }),
        )
        .await;
    assert!(
        missing
            .unwrap_err()
            .to_string()
            .to_lowercase()
            .contains("not")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn comments_are_refused_on_markdown_and_without_text_or_anchor() {
    let rig = rig().await;
    let md = publish_plan(&rig, "# Plan\n", "v1").await;
    let err = add_comment(&rig, &md, json!({ "exact": "Plan" }), "", "hi")
        .await
        .unwrap_err();
    assert!(err.contains("HTML and Mermaid"), "{err}");

    let id = publish_html(&rig, FLOW_V1, "h1").await;
    assert!(
        add_comment(&rig, &id, json!({ "exact": "Receiving" }), "", "   ")
            .await
            .is_err()
    );
    assert!(
        add_comment(&rig, &id, json!({ "prefix": "x" }), "", "hi")
            .await
            .is_err()
    );
    assert!(
        add_comment(&rig, "missing", json!({ "exact": "Receiving" }), "", "hi")
            .await
            .is_err()
    );
    assert!(artifact(&rig, &id).comments.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn comment_anchors_survive_revisions_until_the_text_goes() {
    let rig = rig().await;
    let id = publish_html(&rig, FLOW_V1, "v1").await;
    add_comment(
        &rig,
        &id,
        json!({ "id": "intake", "exact": "Receiving" }),
        "",
        "by id",
    )
    .await
    .unwrap();
    add_comment(
        &rig,
        &id,
        json!({ "exact": "Scan the pallet label" }),
        "",
        "by quote",
    )
    .await
    .unwrap();
    let statuses = |plan: &Value| -> Vec<String> {
        plan["comments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["anchorStatus"].as_str().unwrap().to_owned())
            .collect()
    };
    let plan = tool(&rig, &rig.token, "artifact_get_plan", json!({}))
        .await
        .unwrap();
    assert_eq!(statuses(&plan), ["found", "found"]);
    assert_eq!(plan["comments"][0]["anchor"]["id"], "intake");
    assert_eq!(plan["comments"][1]["quote"], "Scan the pallet label");

    // r2 drops the id but keeps both texts: both still found (by quote).
    publish_html(
        &rig,
        "<h2>Receiving</h2><p>Scan the pallet label first.</p>",
        "v2",
    )
    .await;
    let plan = tool(&rig, &rig.token, "artifact_get_plan", json!({}))
        .await
        .unwrap();
    assert_eq!(plan["revision"], 2);
    assert_eq!(statuses(&plan), ["found", "found"]);

    // r3 removes the text: both outdated, but still listed.
    publish_html(&rig, "<h2>Dock</h2><p>Check the seal.</p>", "v3").await;
    let plan = tool(&rig, &rig.token, "artifact_get_plan", json!({}))
        .await
        .unwrap();
    assert_eq!(statuses(&plan), ["outdated", "outdated"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn publishing_with_addressed_comments_resolves_them_and_get_plan_lists_only_open_ones() {
    let rig = rig().await;
    let id = publish_html(&rig, FLOW_V1, "v1").await;
    for text in ["one", "two", "three"] {
        add_comment(
            &rig,
            &id,
            json!({ "id": "intake", "exact": "Receiving" }),
            "",
            text,
        )
        .await
        .unwrap();
    }
    std::fs::write(
        rig.worktree.join("flow.fragment.html"),
        "<h2 id=\"intake\">Receiving</h2><p>New.</p>",
    )
    .unwrap();
    let reply = publish(
        &rig,
        &rig.token,
        json!({ "path": "flow.fragment.html", "title": "Flow", "role": "plan", "note": "v2",
                "addressedComments": ["c-1", "C-3", "C-99"], "idempotencyKey": "v2" }),
    )
    .await;
    assert_eq!(reply["revision"], 2);
    let row = artifact(&rig, &id);
    for n in [0usize, 2] {
        let c = &row.comments[n];
        assert!(!c.is_open());
        assert_eq!(c.resolved_by.as_deref(), Some("agent"));
        assert_eq!(c.addressed_in, Some(2));
        assert!(c.resolved_at.is_some());
    }
    assert!(row.comments[1].is_open());
    let plan = tool(&rig, &rig.token, "artifact_get_plan", json!({}))
        .await
        .unwrap();
    let open = plan["comments"].as_array().unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0]["id"], "C-2");
    assert_eq!(open[0]["anchor"]["id"], "intake");
    assert_eq!(open[0]["quote"], "Receiving");
}

#[tokio::test(flavor = "multi_thread")]
async fn comments_trim_to_the_limit_dropping_resolved_first() {
    let rig = rig().await;
    let id = publish_html(&rig, FLOW_V1, "v1").await;
    for n in 0..mast_proto::artifacts::MAX_COMMENTS {
        add_comment(&rig, &id, json!({ "id": "intake" }), "", &format!("c{n}"))
            .await
            .unwrap();
    }
    rig.client
        .call(
            methods::ARTIFACT_RESOLVE_COMMENT,
            json!({ "artifactId": id, "commentId": "C-5", "resolved": true }),
        )
        .await
        .unwrap();
    add_comment(&rig, &id, json!({ "id": "intake" }), "", "overflow")
        .await
        .unwrap();
    let row = artifact(&rig, &id);
    assert_eq!(row.comments.len(), mast_proto::artifacts::MAX_COMMENTS);
    assert!(
        row.comments.iter().all(|c| c.id != "C-5"),
        "resolved dropped first"
    );
    assert!(row.comments.iter().any(|c| c.id == "C-1"));
    // Nothing resolved: the oldest goes.
    add_comment(&rig, &id, json!({ "id": "intake" }), "", "again")
        .await
        .unwrap();
    let row = artifact(&rig, &id);
    assert_eq!(row.comments.len(), mast_proto::artifacts::MAX_COMMENTS);
    assert!(row.comments.iter().all(|c| c.id != "C-1"));
}

#[tokio::test(flavor = "multi_thread")]
async fn publishing_and_resolving_trigger_the_background_sync_without_a_tick() {
    let rig = rig().await;
    // No direct `reconcile`: only the event-driven loop can create these, and
    // the 5 minute safety sweep is far outside this deadline.
    let id = publish_plan(&rig, PLAN_V1, "v1").await;
    let started = std::time::Instant::now();
    while open_texts(&rig, &id).is_empty() {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "no event-driven pass"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        open_texts(&rig, &id),
        ["3 open questions in Receiving plan"]
    );
    let narrow = rig.core.workspace.artifact_question_requests(SPACE);
    let full = mast_engine::work_outline::WorkOutlineService::new(rig.core.workspace.clone())
        .snapshot(SPACE).user_action_requests;
    assert_eq!(narrow, full, "narrow request read must match full snapshot");
    // Dropping every question resolves the requests on the next event.
    publish_plan(&rig, "# Plan\n\nAll settled.\n", "v2").await;
    let started = std::time::Instant::now();
    while !open_texts(&rig, &id).is_empty() {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "no event-driven resolve"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn artifact_sync_ignores_unrelated_friction_writes() {
    use std::sync::atomic::Ordering;
    mast_engine::artifact_questions::BENCH_DIAGNOSTICS.store(true, Ordering::Relaxed);
    let rig = rig().await;
    let id = publish_plan(&rig, PLAN_V1, "friction-test").await;
    let started = std::time::Instant::now();
    while open_texts(&rig, &id).is_empty() {
        assert!(started.elapsed() < Duration::from_secs(5));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let before = mast_engine::artifact_questions::BENCH_PASS_COUNT.load(Ordering::Relaxed);
    let report: mast_proto::FrictionReport = serde_json::from_value(json!({
        "id":"friction-test", "kind":"bug", "summary":"test", "whatHappened":"test",
        "workaround":null, "suggestion":null, "approval":null, "severity":null, "links":[],
        "provenance":{"chatId":CHAT,"harness":"mock","model":null,"spaceId":SPACE,
          "workItemId":null,"branch":null,"createdAt":1,"source":"agent"},
        "fingerprint":"friction-test", "occurrences":1,"lastSeen":1,"status":"open"
    })).unwrap();
    rig.core.workspace.record_friction(report).unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(mast_engine::artifact_questions::BENCH_PASS_COUNT.load(Ordering::Relaxed), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn artifact_sync_ignores_chat_message_and_seen_writes() {
    use std::sync::atomic::Ordering;
    mast_engine::artifact_questions::BENCH_DIAGNOSTICS.store(true, Ordering::Relaxed);
    let rig = rig().await;
    let id = publish_plan(&rig, PLAN_V1, "chat-churn-test").await;
    let started = std::time::Instant::now();
    while open_texts(&rig, &id).is_empty() {
        assert!(started.elapsed() < Duration::from_secs(5));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let before = mast_engine::artifact_questions::BENCH_PASS_COUNT.load(Ordering::Relaxed);
    for n in 0..5 {
        rig.core.workspace.note_message(CHAT, &format!("agent message {n}"));
        rig.core.workspace
            .mark_chat_seen(CHAT, chrono::Utc::now() + chrono::Duration::seconds(n))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        mast_engine::artifact_questions::BENCH_PASS_COUNT.load(Ordering::Relaxed),
        before,
        "chat previews and seen markers must not trigger artifact question passes"
    );
    // A Space move and an archive change what the pass reads: each runs one.
    let wait_for_pass = |before: u64, what: &'static str| async move {
        let started = std::time::Instant::now();
        while mast_engine::artifact_questions::BENCH_PASS_COUNT.load(Ordering::Relaxed) == before {
            assert!(started.elapsed() < Duration::from_secs(5), "{what} ran no pass");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        mast_engine::artifact_questions::BENCH_PASS_COUNT.load(Ordering::Relaxed)
    };
    assert!(rig.core.workspace.set_chat_space_for_test(CHAT, "space-elsewhere").unwrap());
    let before = wait_for_pass(before, "moving the chat to another Space").await;
    assert!(rig.core.workspace.set_chat_space_for_test(CHAT, SPACE).unwrap());
    let before = wait_for_pass(before, "moving the chat back").await;
    rig.core.workspace.set_chat_archived(CHAT, true).unwrap();
    wait_for_pass(before, "archiving the chat").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn artifact_sync_rechecks_changes_during_a_pass() {
    use std::sync::atomic::Ordering;
    use mast_engine::artifact_questions::{BENCH_DIAGNOSTICS, BENCH_PASS_COUNT, BENCH_PAUSE_PASS, BENCH_PASS_PAUSED};
    struct Release;
    impl Drop for Release {
        fn drop(&mut self) { BENCH_PAUSE_PASS.store(false, Ordering::Release); }
    }
    BENCH_DIAGNOSTICS.store(true, Ordering::Relaxed);
    let rig = rig().await;
    let id = publish_plan(&rig, PLAN_V1, "mid-pass").await;
    let started = std::time::Instant::now();
    while open_texts(&rig, &id).is_empty() {
        assert!(started.elapsed() < Duration::from_secs(5));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let _release = Release;
    BENCH_PAUSE_PASS.store(true, Ordering::Release);
    let mut row = artifact(&rig, &id);
    row.title = "First update".into();
    rig.core.workspace.put_artifact(&row).unwrap();
    let started = std::time::Instant::now();
    while !BENCH_PASS_PAUSED.load(Ordering::Acquire) {
        assert!(started.elapsed() < Duration::from_secs(5), "pass did not start");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let before = BENCH_PASS_COUNT.load(Ordering::Relaxed);
    row.title = "Second update".into();
    rig.core.workspace.put_artifact(&row).unwrap();
    BENCH_PAUSE_PASS.store(false, Ordering::Release);
    let started = std::time::Instant::now();
    while BENCH_PASS_COUNT.load(Ordering::Relaxed) == before {
        assert!(started.elapsed() < Duration::from_secs(5), "mid-pass change was lost");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn assert_request_link_targets(rig: &Rig, good: Value, bad: Value) {
    let link = json!({"label": "Reference", "target": good});
    let facts = json!([{ "label": "Status", "value": "Ready" }]);
    let created = tool(
        rig,
        &rig.token,
        "work_outline_create_user_action_request",
        json!({
            "request": "Review", "idempotencyKey": "links-good", "links": [link], "facts": facts
        }),
    )
    .await
    .unwrap();
    let id = created["userActionRequestId"].as_str().unwrap();
    let current = tool(rig, &rig.token, "work_outline_read_current", json!({}))
        .await
        .unwrap();
    let request = current["userActionRequests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == id)
        .unwrap();
    assert_eq!(request["links"], json!([link]));
    assert_eq!(request["facts"], facts);
    let detail = tool(
        rig,
        &rig.token,
        "get_user_action_request",
        json!({"requestId": id}),
    )
    .await
    .unwrap();
    assert_eq!(detail["request"]["links"], json!([link]));
    assert_eq!(detail["request"]["facts"], facts);
    let subtree = tool(rig, &rig.token, "work_outline_read_subtree", json!({}))
        .await
        .unwrap();
    let request = subtree["tree"]["openUserActionRequests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == id)
        .unwrap();
    assert_eq!(request["links"], json!([link]));
    assert_eq!(request["facts"], facts);
    let error = tool(rig, &rig.token, "work_outline_create_user_action_request", json!({
        "request": "Review", "idempotencyKey": "links-bad", "links": [{"label": "Bad reference", "target": bad}]
    })).await.unwrap_err();
    assert!(
        error.contains("Bad reference") && error.contains("artifact, file, diff, pr, chat, url")
            && error.contains(r#"{"type":"diff","branch":"feature"}"#)
            && error.contains(r#"{"label":"Plan","target":{"type":"artifact","id":"<artifact id>"}}"#),
        "{error}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn request_link_artifact_scope() {
    let rig = rig().await;
    std::fs::write(rig.worktree.join("link-plan.md"), "# Plan\n").unwrap();
    let own = publish(
        &rig,
        &rig.token,
        json!({"path":"link-plan.md", "title":"Plan", "note":"n", "idempotencyKey":"own-plan"}),
    )
    .await;
    let other = publish(
        &rig,
        &rig.other_token,
        json!({"path":"link-plan.md", "title":"Other", "note":"n", "idempotencyKey":"other-plan"}),
    )
    .await;
    assert_request_link_targets(
        &rig,
        json!({"type":"artifact", "id":own["artifactId"]}),
        json!({"type":"artifact", "id":other["artifactId"]}),
    )
    .await;
    let error = tool(&rig, &rig.token, "work_outline_create_user_action_request", json!({"request":"Review", "idempotencyKey":"missing-artifact", "links":[{"label":"Missing", "target":{"type":"artifact", "id":"absent"}}]})).await.unwrap_err();
    assert!(error.contains("Missing"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn request_link_file_scope() {
    let rig = rig().await;
    assert_request_link_targets(
        &rig,
        json!({"type":"file", "path":"README.md", "line":1}),
        json!({"type":"file", "path":"../outside"}),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn request_link_diff_target() {
    let rig = rig().await;
    assert_request_link_targets(
        &rig,
        json!({"type":"diff", "branch":"feature"}),
        json!({"type":"diff", "branch":""}),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn request_link_pull_request_url() {
    let rig = rig().await;
    assert_request_link_targets(
        &rig,
        json!({"type":"pr", "url":"https://github.com/org/repo/pull/123"}),
        json!({"type":"pr", "url":"https://github.com/org/repo/issues/123"}),
    )
    .await;
    let result = tool(&rig, &rig.token, "work_outline_create_user_action_request", json!({"request":"Review", "idempotencyKey":"gitlab", "links":[{"label":"GitLab", "target":{"type":"pr", "url":"https://gitlab.com/group/project/-/merge_requests/12"}}]})).await;
    assert!(result.is_ok(), "{result:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn request_link_chat_scope() {
    let rig = rig().await;
    assert_request_link_targets(
        &rig,
        json!({"type":"chat", "id":CHAT}),
        json!({"type":"chat", "id":OTHER_CHAT}),
    )
    .await;
    let error = tool(&rig, &rig.token, "work_outline_create_user_action_request", json!({"request":"Review", "idempotencyKey":"missing-chat", "links":[{"label":"Missing", "target":{"type":"chat", "id":"absent"}}]})).await.unwrap_err();
    assert!(error.contains("Missing"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn request_link_https_url() {
    let rig = rig().await;
    assert_request_link_targets(
        &rig,
        json!({"type":"url", "url":"https://example.com/"}),
        json!({"type":"url", "url":"http://example.com/"}),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn request_link_and_fact_limits() {
    let rig = rig().await;
    let link =
        json!({"label":"x".repeat(40), "target":{"type":"url", "url":"https://example.com"}});
    let fact = json!({"label":"x".repeat(40), "value":"x".repeat(120)});
    let create = |key: &str, links: Value, facts: Value| json!({"request":"Review", "idempotencyKey":key, "links":links, "facts":facts});
    tool(
        &rig,
        &rig.token,
        "work_outline_create_user_action_request",
        create(
            "limits-good",
            json!(vec![link.clone(); 8]),
            json!(vec![fact.clone(); 8]),
        ),
    )
    .await
    .unwrap();
    // Too many links or facts is still refused.
    for (key, links, facts) in [
        ("links-count", json!(vec![link.clone(); 9]), json!([])),
        ("facts-count", json!([]), json!(vec![fact.clone(); 9])),
    ] {
        assert!(
            tool(
                &rig,
                &rig.token,
                "work_outline_create_user_action_request",
                create(key, links, facts)
            )
            .await
            .is_err(),
            "{key}"
        );
    }
    // Over-long labels and values are truncated and accepted with a warning.
    for (key, links, facts) in [
        (
            "link-label",
            json!([{ "label":"x".repeat(41), "target":{"type":"url", "url":"https://example.com"}}]),
            json!([]),
        ),
        (
            "fact-label",
            json!([]),
            json!([{ "label":"x".repeat(41), "value":"v"}]),
        ),
        (
            "fact-value",
            json!([]),
            json!([{ "label":"x", "value":"x".repeat(121)}]),
        ),
    ] {
        let reply = tool(
            &rig,
            &rig.token,
            "work_outline_create_user_action_request",
            create(key, links, facts),
        )
        .await
        .unwrap_or_else(|error| panic!("{key}: {error:?}"));
        let warnings = reply["warnings"].as_array().map_or(0, Vec::len);
        assert!(
            warnings > 0,
            "{key}: expected a truncation warning, got {reply}"
        );
    }
}


#[tokio::test(flavor = "multi_thread")]
async fn decision_sheet_publish_validates_before_recording_revisions() {
    let rig = rig().await;
    let path = rig.worktree.join("sheet.json");
    let good = include_str!("../../../docs/artifact-kit/decision-sheet-example.json");
    std::fs::write(&path, good).unwrap();
    let args = |key: &str| json!({"path": path, "title": "Sheet", "kind": "decision-sheet", "note": "test", "idempotencyKey": key});
    let first = publish(&rig, &rig.token, args("sheet-one")).await;
    let id = first["artifactId"].as_str().unwrap();
    assert_eq!(artifact(&rig, id).kind, ArtifactKind::DecisionSheet);
    let mut bad: Value = serde_json::from_str(good).unwrap();
    bad["flows"][0]["steps"][0]["status"]["state"] = json!("unknown");
    std::fs::write(&path, bad.to_string()).unwrap();
    let error = tool(&rig, &rig.token, "artifact_publish", args("sheet-bad"))
        .await
        .unwrap_err();
    assert!(error.contains("invalid status"), "{error}");
    assert_eq!(artifact(&rig, id).current_revision, 1);
    let changed = good.replace("Kit scheduled sections", "Kit schedule decisions");
    std::fs::write(&path, changed).unwrap();
    let second = publish(&rig, &rig.token, args("sheet-two")).await;
    assert_eq!(second["artifactId"], id);
    assert_eq!(second["revision"], 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn sheet_decision_batch_rejects_invalid_rows_without_partial_write() {
    let rig = rig().await;
    let path = rig.worktree.join("sheet.json");
    let source = r#"{"kind":"decision-sheet","title":"T","flows":[{"id":"D-2","title":"Flow","optional":true,"status":{"state":"open"},"recommendation":"Proceed","question":"Proceed?","steps":[]},{"id":"D-4","title":"Other","optional":true,"status":{"state":"open"},"recommendation":"Proceed","question":"Proceed?","steps":[]}]}"#;
    std::fs::write(&path, source).unwrap();
    let published = publish(&rig, &rig.token, json!({"path": path, "title": "Sheet", "kind": "decision-sheet", "note": "test", "idempotencyKey": "sheet-decisions"})).await;
    let id = published["artifactId"].as_str().unwrap();
    let call = |revision, second: &str| json!({"artifactId": id, "revision": revision, "decisions": [
        {"rowId":"D-2", "outcome":"decided", "overrideRecommendation":true, "note":"Use UTC"}, {"rowId":second, "outcome":"rejected", "note":"too slow"}
    ]});
    assert!(rig.client.call(methods::ARTIFACT_SUBMIT_SHEET_DECISIONS, call(1, "missing")).await.is_err());
    assert!(rig.client.call(methods::ARTIFACT_SUBMIT_SHEET_DECISIONS, call(2, "D-4")).await.is_err());
    assert!(artifact(&rig, id).decisions.is_empty());
    let reply = rig.client.call(methods::ARTIFACT_SUBMIT_SHEET_DECISIONS, call(1, "D-4")).await.unwrap();
    assert_eq!(reply["decisions"].as_array().unwrap().len(), 2);
    let saved = artifact(&rig, id).decisions;
    assert_eq!(saved.len(), 2);
    assert_eq!(saved[0].revision, 1);
    assert_eq!(saved[0].at, saved[1].at);
    assert_eq!(saved[1].note.as_deref(), Some("too slow"));
    let result = tool(&rig, &rig.token, "artifact_get_decisions", json!({"artifactId": id})).await.unwrap();
    assert_eq!(result["decisions"].as_array().unwrap().len(), 2);
    assert_eq!(result["decisions"][0]["answer"], "Use UTC");
    assert_eq!(result["decisions"][0]["overrideRecommendation"], true);
    assert_eq!(result["orphanedRowIds"], json!([]));
    assert!(tool(&rig, &rig.other_token, "artifact_get_decisions", json!({"artifactId": id})).await.is_err());
    let mut revised: Value = serde_json::from_str(source).unwrap();
    revised["flows"].as_array_mut().unwrap().pop();
    std::fs::write(&path, revised.to_string()).unwrap();
    let republished = publish(&rig, &rig.token, json!({"path": path, "title": "Sheet", "kind": "decision-sheet", "note": "revision", "idempotencyKey": "sheet-decisions-revision"})).await;
    assert_eq!(republished["orphanedRowIds"], json!(["D-4"]));
    assert_eq!(artifact(&rig, id).decisions.len(), 2);
    rig.client.call(methods::ARTIFACT_SUBMIT_SHEET_DECISIONS, json!({"artifactId":id, "revision":2, "decisions":[{"rowId":"D-2", "outcome":"rejected"}]})).await.unwrap();
    let decisions = artifact(&rig, id).decisions;
    assert_eq!(decisions.len(), 2);
    assert_eq!(decisions.iter().find(|d| d.row_id == "D-2").unwrap().revision, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn sheet_option_decision_round_trips() {
    let rig = rig().await;
    let path = rig.worktree.join("options.json");
    std::fs::write(&path, r#"{"kind":"decision-sheet","title":"T","flows":[{"id":"D-2","title":"Flow","status":{"state":"open"},"recommendation":"Save","recommendedOption":"save","options":[{"id":"save","label":"Save"},{"id":"night","label":"Night"}],"steps":[]}]}"#).unwrap();
    let published = publish(&rig, &rig.token, json!({"path":path,"title":"Sheet","kind":"decision-sheet","idempotencyKey":"option-sheet"})).await;
    let id = published["artifactId"].as_str().unwrap();
    let decision = |label| json!({"artifactId":id,"revision":1,"decisions":[{"rowId":"D-2","outcome":"option","optionId":"night","label":label}]});
    assert!(rig.client.call(methods::ARTIFACT_SUBMIT_SHEET_DECISIONS, decision("Wrong")).await.is_err());
    rig.client.call(methods::ARTIFACT_SUBMIT_SHEET_DECISIONS, decision("Night")).await.unwrap();
    let result = tool(&rig, &rig.token, "artifact_get_decisions", json!({"artifactId":id})).await.unwrap();
    assert_eq!(result["decisions"][0]["optionId"], "night");
    assert_eq!(result["decisions"][0]["label"], "Night");
    assert_eq!(result["decisions"][0]["outcome"], "option");
}

#[tokio::test(flavor = "multi_thread")]
async fn sheet_has_one_required_action_that_tracks_open_rows() {
    let rig = rig().await;
    let path = rig.worktree.join("sheet.json");
    let source = r#"{"kind":"decision-sheet","title":"T","flows":[{"id":"D-2","title":"Flow","status":{"state":"open"},"recommendation":"Proceed","question":"Proceed?","steps":[]},{"id":"D-4","title":"Other","optional":true,"status":{"state":"open"},"recommendation":"Proceed","question":"Proceed?","steps":[]}]}"#;
    std::fs::write(&path, source).unwrap();
    let published = publish(&rig, &rig.token, json!({"path": path, "title": "Sheet", "kind": "decision-sheet", "note": "test", "idempotencyKey": "sheet-action"})).await;
    let id = published["artifactId"].as_str().unwrap();
    let sync = ArtifactQuestionSync::new(rig.core.artifacts.clone());
    let open = || {
        mast_engine::work_outline::WorkOutlineService::new(rig.core.workspace.clone()).snapshot(SPACE)
            .user_action_requests.into_iter().filter(|r| r.is_open() && r.dedupe_key.as_deref() == Some(format!("artsheet:{id}").as_str())).collect::<Vec<_>>()
    };
    sync.reconcile(id);
    let first = open();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].text, "Decide 2 open rows in Sheet");
    let request_id = first[0].id.clone();
    rig.client.call(methods::ARTIFACT_SUBMIT_SHEET_DECISIONS, json!({"artifactId": id, "revision": 1, "decisions": [{"rowId":"D-2", "outcome":"decided"}]})).await.unwrap();
    assert_eq!(open()[0].text, "D-4: Proceed?");
    assert_eq!(open()[0].id, request_id);
    rig.client.call(methods::ARTIFACT_SUBMIT_SHEET_DECISIONS, json!({"artifactId": id, "revision": 1, "decisions": [{"rowId":"D-4", "outcome":"rejected"}]})).await.unwrap();
    assert!(open().is_empty());
    // Only the row whose question changed opens again; D-4 stays decided.
    std::fs::write(&path, source.replace("Flow", "Updated flow")).unwrap();
    publish(&rig, &rig.token, json!({"path": path, "title": "Sheet", "kind": "decision-sheet", "note": "reopen", "idempotencyKey": "sheet-action-reopen"})).await;
    sync.reconcile(id);
    assert_eq!(open().len(), 1);
    assert_eq!(open()[0].text, "D-2: Proceed?");
    assert!(open()[0].info.as_deref().unwrap().contains("Revision 2"));
}

const OPTION_SHEET: &str = r#"{"kind":"decision-sheet","title":"T","flows":[{"id":"D-1","title":"Storage","status":{"state":"open"},"recommendation":null,"question":"Where do sheets live?","options":[{"id":"repo","label":"In the repo","detail":"Versioned with code"},{"id":"store","label":"In the artifact store","detail":null}],"recommendedOption":"store","steps":[]},{"id":"D-2","title":"Flow","status":{"state":"open"},"recommendation":"Proceed","question":"Proceed?","steps":[]}]}"#;

fn sheet_cards(rig: &Rig, id: &str) -> Vec<mast_proto::work_outline_user_actions::UserActionRequestView> {
    mast_engine::work_outline::WorkOutlineService::new(rig.core.workspace.clone()).snapshot(SPACE)
        .user_action_requests.into_iter().filter(|r| r.is_open() && r.dedupe_key.as_deref() == Some(format!("artsheet:{id}").as_str())).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn sheet_card_shows_open_questions_inline() {
    let rig = rig().await;
    let path = rig.worktree.join("sheet.json");
    std::fs::write(&path, OPTION_SHEET).unwrap();
    let published = publish(&rig, &rig.token, json!({"path": path, "title": "Sheet", "kind": "decision-sheet", "note": "test", "idempotencyKey": "sheet-inline"})).await;
    let id = published["artifactId"].as_str().unwrap();
    let sync = ArtifactQuestionSync::new(rig.core.artifacts.clone());
    sync.reconcile(id);
    let cards = sheet_cards(&rig, id);
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].text, "Decide 2 open rows in Sheet");
    let info = cards[0].info.as_deref().unwrap();
    for expected in ["**D-1 · Storage**", "Where do sheets live?", "- In the repo: Versioned with code",
        "- In the artifact store **(recommended)**", "**D-2 · Flow**", "Proceed?", "Recommended: Proceed", "[Open sheet](", "Revision 1"] {
        assert!(info.contains(expected), "{expected:?} missing from {info}");
    }
    assert!(!info.contains("In the repo **(recommended)**"));
    rig.client.call(methods::ARTIFACT_SUBMIT_SHEET_DECISIONS, json!({"artifactId": id, "revision": 1, "decisions": [{"rowId":"D-2", "outcome":"decided"}]})).await.unwrap();
    let cards = sheet_cards(&rig, id);
    assert_eq!(cards[0].text, "D-1: Where do sheets live?");
    assert!(!cards[0].info.as_deref().unwrap().contains("D-2"));
}

#[tokio::test(flavor = "multi_thread")]
async fn decided_sheet_rows_stay_decided_across_republish_and_hand_off() {
    let rig = rig().await;
    let path = rig.worktree.join("sheet.json");
    std::fs::write(&path, OPTION_SHEET).unwrap();
    let args = |key: &str| json!({"path": path, "title": "Sheet", "kind": "decision-sheet", "note": "test", "idempotencyKey": key});
    let published = publish(&rig, &rig.token, args("sheet-keep-1")).await;
    let id = published["artifactId"].as_str().unwrap().to_owned();
    let sync = ArtifactQuestionSync::new(rig.core.artifacts.clone());
    sync.reconcile(&id);
    rig.client.call(methods::ARTIFACT_SUBMIT_SHEET_DECISIONS, json!({"artifactId": id, "revision": 1, "decisions": [
        {"rowId":"D-1", "outcome":"option", "optionId":"store", "label":"In the artifact store"},
        {"rowId":"D-2", "outcome":"decided"}]})).await.unwrap();
    sync.reconcile(&id);
    assert!(sheet_cards(&rig, &id).is_empty());
    // A re-publish that leaves the rows "open" in the JSON (only the sheet
    // title changed) does not ask again.
    std::fs::write(&path, OPTION_SHEET.replace(r#""title":"T""#, r#""title":"T2""#)).unwrap();
    publish(&rig, &rig.token, args("sheet-keep-2")).await;
    sync.reconcile(&id);
    assert_eq!(artifact(&rig, &id).current_revision, 2);
    assert!(sheet_cards(&rig, &id).is_empty());
    // Hand-off: another Chat takes the item and publishes revision 3.
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({"op":"assignChatToWorkItem", "chatId":OTHER_CHAT, "workItemId":rig.item, "operationId":"assign-sheet-keeper"})).await.unwrap();
    std::fs::write(&path, OPTION_SHEET.replace(r#""title":"T""#, r#""title":"T3""#)).unwrap();
    publish(&rig, &rig.other_token, args("sheet-keep-3")).await;
    sync.reconcile(&id);
    sync.reconcile(&id);
    assert_eq!(artifact(&rig, &id).current_revision, 3);
    assert!(sheet_cards(&rig, &id).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_copy_of_a_decided_sheet_raises_nothing() {
    let rig = rig().await;
    let first = rig.worktree.join("sheet.json");
    std::fs::write(&first, OPTION_SHEET).unwrap();
    let published = publish(&rig, &rig.token, json!({"path": first, "title": "Sheet", "kind": "decision-sheet", "note": "test", "idempotencyKey": "sheet-copy-1"})).await;
    let id = published["artifactId"].as_str().unwrap().to_owned();
    rig.client.call(methods::ARTIFACT_SUBMIT_SHEET_DECISIONS, json!({"artifactId": id, "revision": 1, "decisions": [
        {"rowId":"D-1", "outcome":"option", "optionId":"store", "label":"In the artifact store"}]})).await.unwrap();
    let second = rig.worktree.join("copy").join("decision-sheet.json");
    std::fs::create_dir_all(second.parent().unwrap()).unwrap();
    std::fs::write(&second, OPTION_SHEET).unwrap();
    let copy = publish(&rig, &rig.token, json!({"path": second, "title": "Sheet copy", "kind": "decision-sheet", "note": "copy", "idempotencyKey": "sheet-copy-2"})).await;
    let copy = copy["artifactId"].as_str().unwrap().to_owned();
    assert_ne!(copy, id);
    let sync = ArtifactQuestionSync::new(rig.core.artifacts.clone());
    sync.reconcile(&copy);
    let cards = sheet_cards(&rig, &copy);
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].text, "D-2: Proceed?", "D-1 was decided on the first copy");
    // A copy whose D-1 asks something else is a new question.
    std::fs::write(&second, OPTION_SHEET.replace("Where do sheets live?", "Where do sheets go?")).unwrap();
    publish(&rig, &rig.token, json!({"path": second, "title": "Sheet copy", "kind": "decision-sheet", "note": "changed", "idempotencyKey": "sheet-copy-3"})).await;
    sync.reconcile(&copy);
    assert_eq!(sheet_cards(&rig, &copy)[0].text, "Decide 2 open rows in Sheet copy");
}

#[tokio::test(flavor = "multi_thread")]
async fn resolved_sheet_card_is_remembered_past_the_resolved_history_cap() {
    let rig = rig().await;
    let path = rig.worktree.join("sheet.json");
    std::fs::write(&path, OPTION_SHEET).unwrap();
    let published = publish(&rig, &rig.token, json!({"path": path, "title": "Sheet", "kind": "decision-sheet", "note": "test", "idempotencyKey": "sheet-cap"})).await;
    let id = published["artifactId"].as_str().unwrap().to_owned();
    let sync = ArtifactQuestionSync::new(rig.core.artifacts.clone());
    sync.reconcile(&id);
    let card = sheet_cards(&rig, &id)[0].id.clone();
    outline(&rig.client, json!({"op":"resolveUserActionRequest", "userActionRequestId":card,
        "note":"Settled in another chat", "operationId":"sheet-cap-resolve"})).await;
    sync.reconcile(&id);
    assert!(sheet_cards(&rig, &id).is_empty());
    // Bury the resolved card under more resolved requests than the cap keeps.
    for n in 0..mast_proto::work_outline_user_actions::user_action_limits::MAX_RECENT_RESOLVED_REQUESTS + 5 {
        let created = outline(&rig.client, json!({"op":"createUserActionRequest", "workItemId":rig.item,
            "origin":{"kind":"chat", "chatId":CHAT}, "text":format!("Filler {n}"),
            "dedupeKey":format!("filler-{n}"), "operationId":format!("filler-create-{n}")})).await;
        outline(&rig.client, json!({"op":"resolveUserActionRequest", "userActionRequestId":created["userActionRequestId"],
            "note":"done", "operationId":format!("filler-resolve-{n}")})).await;
    }
    sync.reconcile(&id);
    sync.reconcile_all();
    assert!(sheet_cards(&rig, &id).is_empty(), "a resolved sheet card must not come back after newer requests push it out of the history cap");
}

#[tokio::test(flavor = "multi_thread")]
async fn sheet_republication_updates_the_same_open_card() {
    let rig = rig().await;
    let path = rig.worktree.join("sheet.json");
    let source = r#"{"kind":"decision-sheet","title":"T","flows":[{"id":"D-2","title":"Flow","status":{"state":"open"},"recommendation":"Proceed","question":"Proceed?","steps":[]}]}"#;
    std::fs::write(&path, source).unwrap();
    let args = |key: &str| json!({"path":path,"title":"Sheet","kind":"decision-sheet","note":"test","idempotencyKey":key});
    let first = publish(&rig, &rig.token, args("sheet-republish-1")).await;
    let id = first["artifactId"].as_str().unwrap();
    let sync = ArtifactQuestionSync::new(rig.core.artifacts.clone());
    let outline = mast_engine::work_outline::WorkOutlineService::new(rig.core.workspace.clone());
    sync.reconcile(id);
    let cards = || outline.snapshot(SPACE).user_action_requests.into_iter().filter(|r| r.is_open() && r.dedupe_key.as_deref() == Some(format!("artsheet:{id}").as_str())).collect::<Vec<_>>();
    let card_id = cards()[0].id.clone();
    std::fs::write(&path, source.replace("Proceed?", "Proceed now?")).unwrap();
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({"op":"assignChatToWorkItem", "chatId":OTHER_CHAT, "workItemId":rig.item, "operationId":"assign-sheet-publisher"})).await.unwrap();
    publish(&rig, &rig.other_token, args("sheet-republish-2")).await;
    sync.reconcile(id);
    let cards = cards();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].id, card_id);
    assert_eq!(cards[0].chat_id, OTHER_CHAT);
    assert_eq!(artifact(&rig, id).current_owner_chat_id(), Some(OTHER_CHAT));
    assert!(cards[0].info.as_deref().unwrap().contains("Revision 2"));
    rig.client.call(methods::MUTATE, json!({"op":"setChatArchived", "chatId":OTHER_CHAT, "archived":true})).await.unwrap();
    sync.reconcile(id);
    let fallback = outline.snapshot(SPACE).user_action_requests.into_iter().find(|r| r.id == card_id).unwrap();
    assert_eq!(fallback.chat_id, CHAT);
    rig.client.call(methods::MUTATE, json!({"op":"setChatArchived", "chatId":OTHER_CHAT, "archived":false})).await.unwrap();
    sync.reconcile(id);
    rig.client.call(methods::WORK_OUTLINE_MUTATE, json!({"op":"resolveUserActionRequest", "userActionRequestId":card_id,
        "note":"I'll return to this", "operationId":"resolve-sheet-card"})).await.unwrap();
    sync.reconcile(id);
    sync.reconcile(id);
    let open_cards = || outline.snapshot(SPACE).user_action_requests.into_iter().filter(|r| r.is_open() && r.dedupe_key.as_deref() == Some(format!("artsheet:{id}").as_str())).collect::<Vec<_>>();
    assert!(open_cards().is_empty());
    std::fs::write(&path, source.replace("Proceed?", "Proceed later?")).unwrap();
    publish(&rig, &rig.token, args("sheet-republish-3")).await;
    sync.reconcile(id);
    assert_eq!(open_cards().len(), 1);
    assert_ne!(open_cards()[0].id, card_id);
}

#[tokio::test(flavor = "multi_thread")]
async fn plan_answers_are_recorded_as_one_batch() {
    let rig = rig().await;
    let id = publish_plan(&rig, PLAN_V1, "v1").await;
    let invalid = json!({"artifactId":id,"revision":1,"answers":[{"questionId":"Q-1","answer":"yes"},{"questionId":"Q-99","answer":"no"}]});
    assert!(rig.client.call(methods::ARTIFACT_ANSWER_QUESTIONS, invalid).await.is_err());
    assert!(artifact(&rig, &id).answers.is_empty());
    let valid = json!({"artifactId":id,"revision":1,"answers":[{"questionId":"Q-1","answer":"yes"},{"questionId":"Q-2","answer":"UTC"}]});
    let result = rig.client.call(methods::ARTIFACT_ANSWER_QUESTIONS, valid).await.unwrap();
    assert_eq!(result["answers"].as_array().unwrap().len(), 2);
    let answers = artifact(&rig, &id).answers;
    assert_eq!(answers.len(), 2);
    assert_eq!(answers[0].at, answers[1].at);
}

#[tokio::test(flavor = "multi_thread")]
async fn structured_plan_publish_and_get_round_trip() {
    let rig = rig().await;
    let path = rig.worktree.join("plan.json");
    let source = include_str!("../../../docs/artifact-kit/plan-example.json");
    std::fs::write(&path, source).unwrap();
    let first = publish(&rig, &rig.token, json!({"path":path, "title":"Structured plan", "kind":"plan", "role":"plan", "pinAsPlan":true, "idempotencyKey":"structured-plan"})).await;
    assert_eq!(
        artifact(&rig, first["artifactId"].as_str().unwrap()).kind,
        ArtifactKind::Plan
    );
    assert!(!first["warnings"].as_array().unwrap().is_empty());
    let fetched = tool(&rig, &rig.token, "artifact_get_plan", json!({}))
        .await
        .unwrap();
    assert_eq!(
        fetched["plan"],
        serde_json::from_str::<Value>(source).unwrap()
    );
    assert_eq!(fetched["openQuestions"], 1);
    let id = first["artifactId"].as_str().unwrap();
    ArtifactQuestionSync::new(rig.core.artifacts.clone()).reconcile(id);
    let cards = requests(&rig, id);
    assert_eq!(cards.iter().filter(|card| card.is_open()).count(), 1);
    assert!(cards.iter().any(|card| card.is_open() && card.info.as_deref().unwrap().contains("Should filters be included?")));
    let mut invalid: Value = serde_json::from_str(source).unwrap();
    invalid["tickets"][0]["goal"] = json!("");
    std::fs::write(&path, invalid.to_string()).unwrap();
    assert!(tool(&rig, &rig.token, "artifact_publish", json!({"path":path, "title":"Structured plan", "kind":"plan", "idempotencyKey":"bad-plan"})).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn structured_plan_validates_readable_sheet_rows() {
    let rig = rig().await;
    let sheet_path = rig.worktree.join("sheet.json");
    let sheet = r#"{"kind":"decision-sheet","title":"Sheet","flows":[{"id":"event-order","title":"Order","status":{"state":"decided","date":"2026-01-01"},"steps":[]}] }"#;
    std::fs::write(&sheet_path, sheet).unwrap();
    let published = publish(&rig, &rig.token, json!({"path": sheet_path, "title":"Sheet", "kind":"decision-sheet", "idempotencyKey":"plan-sheet"})).await;
    let path = rig.worktree.join("plan.json");
    let mut plan: Value = serde_json::from_str(include_str!("../../../docs/artifact-kit/plan-example.json")).unwrap();
    plan["sheet"]["ref"] = json!(format!("mast-artifact:{}", published["artifactId"].as_str().unwrap()));
    std::fs::write(&path, plan.to_string()).unwrap();
    let reply = publish(&rig, &rig.token, json!({"path":path,"title":"Plan","kind":"plan","idempotencyKey":"valid-plan-sheet"})).await;
    assert_eq!(reply["warnings"], json!([]));
    plan["tickets"][0]["behavior"][0]["row"] = json!("missing");
    std::fs::write(&path, plan.to_string()).unwrap();
    let error = tool(&rig, &rig.token, "artifact_publish", json!({"path":path,"title":"Plan","kind":"plan","idempotencyKey":"invalid-plan-sheet"})).await.unwrap_err();
    assert!(error.contains("tickets[0].behavior[0].row"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn structured_plan_card_tracks_its_sheet_decision() {
    let rig = rig().await;
    let sheet_path = rig.worktree.join("linked-sheet.json");
    std::fs::write(&sheet_path, r#"{"kind":"decision-sheet","title":"Sheet","flows":[{"id":"D-2","title":"Flow","status":{"state":"open"},"recommendation":"Proceed","question":"Proceed?","steps":[]}]}"#).unwrap();
    let sheet = publish(&rig, &rig.token, json!({"path":sheet_path,"title":"Sheet","kind":"decision-sheet","idempotencyKey":"linked-sheet"})).await;
    let sheet_id = sheet["artifactId"].as_str().unwrap();
    let plan_path = rig.worktree.join("linked-plan.json");
    let plan = json!({"kind":"plan", "title":"Plan", "summary":"Summary", "sheet":{"ref":format!("mast-artifact:{sheet_id}"),"rev":1},
        "questions":[{"id":"Q-1","text":"Proceed?","row":"D-2","blocking":true,"blocks":[],"example":null}]});
    std::fs::write(&plan_path, plan.to_string()).unwrap();
    let published = publish(&rig, &rig.token, json!({"path":plan_path,"title":"Plan","kind":"plan","role":"plan","pinAsPlan":true,"idempotencyKey":"linked-plan"})).await;
    let id = published["artifactId"].as_str().unwrap();
    let sync = ArtifactQuestionSync::new(rig.core.artifacts.clone());
    sync.reconcile(id);
    assert_eq!(open_texts(&rig, id), ["1 open question in Plan"]);
    rig.client.call(methods::ARTIFACT_SUBMIT_SHEET_DECISIONS, json!({"artifactId":sheet_id,"revision":1,"decisions":[{"rowId":"D-2","outcome":"decided"}]})).await.unwrap();
    sync.reconcile(id);
    assert!(open_texts(&rig, id).is_empty());
    let fetched = tool(&rig, &rig.token, "artifact_get_plan", json!({})).await.unwrap();
    assert_eq!(fetched["openQuestions"], 0);
    let revised = std::fs::read_to_string(&sheet_path).unwrap().replace("Proceed?", "Proceed now?");
    std::fs::write(&sheet_path, revised).unwrap();
    publish(&rig, &rig.token, json!({"path":sheet_path,"title":"Sheet","kind":"decision-sheet","idempotencyKey":"linked-sheet-v2"})).await;
    sync.reconcile(id);
    assert_eq!(open_texts(&rig, id), ["1 open question in Plan"]);
}

/// A Background scheduled-run chat on the rig's item, with its own token.
async fn background_run(rig: &Rig, chat: &str, task_id: &str, name: &str) -> (AgentTokenLease, String) {
    mutate(
        &rig.client,
        json!({ "op": "createChat", "chatId": chat, "spaceId": SPACE,
                "deviceId": rig.core.device_id, "cwd": rig.worktree.to_string_lossy() }),
    )
    .await;
    outline(
        &rig.client,
        json!({ "op": "assignChatToWorkItem", "chatId": chat, "workItemId": rig.item,
                "operationId": format!("assign-{chat}") }),
    )
    .await;
    rig.core
        .workspace
        .set_chat_scheduled_task_info(
            chat,
            &mast_proto::ScheduledChat {
                task_id: task_id.into(),
                task_name: name.into(),
                run_id: chat.into(),
                output: mast_proto::ScheduledTaskOutput::Background,
                ..Default::default()
            },
        )
        .unwrap();
    let lease = rig.core.sessions.agent_tokens().mint(chat, &format!("run-{chat}"), SPACE, &rig.core.device_id);
    let token = lease.token().to_owned();
    (lease, token)
}

#[tokio::test(flavor = "multi_thread")]
async fn briefing_read_returns_the_latest_results_with_run_times_for_any_chat() {
    let rig = rig().await;
    let role = mast_proto::ScheduledRunResults::role_for("task-slack");
    let file = rig.worktree.join("slack.md");

    // An ordinary chat cannot write the reserved role, so it cannot spoof a result.
    std::fs::write(&file, "Run: fake\n# Slack\nspoof\n").unwrap();
    let spoof = tool(
        &rig,
        &rig.token,
        "artifact_publish",
        json!({ "path": file.to_string_lossy(), "title": "Results: Slack", "role": role,
                "note": "run", "idempotencyKey": "spoof" }),
    )
    .await
    .unwrap_err();
    assert!(spoof.contains("reserved"), "{spoof}");

    // Each Background run publishes one revision from its own chat.
    let mut leases = Vec::new();
    for (chat, run, body) in [("run-chat-1", "run-1", "all quiet"), ("run-chat-2", "run-2", "2 PRs need review")] {
        let (lease, token) = background_run(&rig, chat, "task-slack", "Slack").await;
        leases.push(lease);
        std::fs::write(&file, format!("Run: {run}\n# Slack\n{body}\n")).unwrap();
        publish(
            &rig,
            &token,
            json!({ "path": file.to_string_lossy(), "title": "Results: Slack", "role": role,
                    "note": "run", "idempotencyKey": format!("scheduled-run-{run}") }),
        )
        .await;
    }
    // An ordinary doc is not a briefing.
    let doc = rig.worktree.join("doc.md");
    std::fs::write(&doc, "# Doc\n").unwrap();
    publish(
        &rig,
        &rig.token,
        json!({ "path": doc.to_string_lossy(), "title": "Doc", "role": "doc", "note": "n",
                "idempotencyKey": "k3" }),
    )
    .await;

    // A chat on another item and a chat with no item both read it.
    for token in [&rig.other_token, &rig.lone_token] {
        let all = tool(&rig, token, "briefing_read", json!({})).await.unwrap();
        let briefings = all["briefings"].as_array().unwrap();
        assert_eq!(briefings.len(), 1, "{all}");
        let slack = &briefings[0];
        assert_eq!(slack["task"], "Slack");
        assert_eq!(slack["revision"], 2);
        assert_eq!(slack["runId"], "run-2");
        assert!(slack["runAt"].as_i64().unwrap() > 0);
        assert!(slack["content"].as_str().unwrap().contains("2 PRs need review"));
        assert_eq!(slack["contentAvailable"], true);
        assert_eq!(all["needYou"], 0);
    }

    // One task by name or id; run times only on request.
    for task in ["slack", "task-slack"] {
        let one = tool(&rig, &rig.other_token, "briefing_read", json!({ "task": task }))
            .await
            .unwrap();
        assert_eq!(one["briefings"][0]["revision"], 2, "{task}");
    }
    let index = tool(&rig, &rig.other_token, "briefing_read", json!({ "index": true }))
        .await
        .unwrap();
    assert_eq!(index["briefings"][0]["content"], Value::Null);
    assert_eq!(index["briefings"][0]["revision"], 2);
    assert_eq!(index["briefings"][0]["contentAvailable"], true);

    let missing = tool(&rig, &rig.other_token, "briefing_read", json!({ "task": "GitHub" }))
        .await
        .unwrap_err();
    assert!(missing.contains("available: Slack"), "{missing}");
    assert!(tool(&rig, "zat_forged", "briefing_read", json!({})).await.is_err());
    drop(leases);
}

fn status_document(stamp: &str) -> String {
    let sections: String = mast_proto::MANAGER_STATUS_SECTIONS
        .iter()
        .map(|s| format!("## {s}\nNone\n\n"))
        .collect();
    format!("Updated: {stamp}\n\n{sections}")
}

fn status_args(content: &str, key: &str) -> Value {
    json!({ "title": "Manager status", "role": "manager-status", "content": content,
            "note": "update", "idempotencyKey": key })
}

#[tokio::test(flavor = "multi_thread")]
async fn the_manager_publishes_its_status_inline_and_reads_it_back_inside_its_project() {
    let rig = rig().await;
    rig.core
        .workspace
        .adopt_standing_role(mast_proto::StandingRoleKind::Manager, &rig.item, CHAT, &[])
        .unwrap();

    let first = publish(&rig, &rig.token, status_args(&status_document("09:00"), "s1")).await;
    assert_eq!(first["revision"], 1);
    let second = publish(&rig, &rig.token, status_args(&status_document("09:05"), "s2")).await;
    assert_eq!(second["revision"], 2);
    assert_eq!(second["artifactId"], first["artifactId"]);
    let row = artifact(&rig, first["artifactId"].as_str().unwrap());
    assert_eq!(row.work_item_id.as_deref(), Some(rig.item.as_str()));
    assert_eq!(row.role.as_deref(), Some("manager-status"));
    let stamp = row.revisions[0].manager_status.clone().expect("the publish stamps the revision");
    assert_eq!(stamp.role_id, format!("manager:{}", rig.item));
    assert_eq!(stamp.chat_id, CHAT);

    let read = tool(&rig, &rig.token, "briefing_read", json!({ "kind": "manager-status" }))
        .await
        .unwrap();
    let entries = read["briefings"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["revision"], 2);
    assert!(entries[0]["content"].as_str().unwrap().contains("Updated: 09:05"));

    // A chat outside any project gets an empty answer, not an error.
    for token in [&rig.other_token, &rig.lone_token] {
        let outside = tool(&rig, token, "briefing_read", json!({ "kind": "manager-status" }))
            .await
            .expect("an out-of-project read is empty, not refused");
        assert!(outside["briefings"].as_array().unwrap().is_empty(), "{outside}");
        assert_eq!(outside["needYou"], 0);
    }
    // The default kind never returns the status record.
    let scheduled = tool(&rig, &rig.token, "briefing_read", json!({})).await.unwrap();
    assert!(scheduled["briefings"].as_array().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn inline_status_publishing_is_only_for_the_manager_and_a_valid_document() {
    let rig = rig().await;
    rig.core
        .workspace
        .adopt_standing_role(mast_proto::StandingRoleKind::Manager, &rig.item, CHAT, &[])
        .unwrap();
    let good = status_document("09:00");
    // Not the manager.
    let err = tool(&rig, &rig.other_token, "artifact_publish", status_args(&good, "a"))
        .await
        .unwrap_err();
    assert!(err.contains("only a project's Manager"), "{err}");
    // A reserved role cannot be published from a file, even by the manager.
    let file = rig.worktree.join("status.md");
    std::fs::write(&file, &good).unwrap();
    let by_path = json!({ "path": file.to_string_lossy(), "title": "Manager status",
                          "role": "manager-status", "note": "n", "idempotencyKey": "b" });
    assert!(tool(&rig, &rig.token, "artifact_publish", by_path).await.is_err());
    // Inline content under another title or role.
    let mut wrong = status_args(&good, "c");
    wrong["title"] = json!("Plan");
    assert!(tool(&rig, &rig.token, "artifact_publish", wrong).await.is_err());
    let mut wrong_role = status_args(&good, "d");
    wrong_role["role"] = json!("doc");
    assert!(tool(&rig, &rig.token, "artifact_publish", wrong_role).await.is_err());
    // Missing sections.
    let bad = tool(&rig, &rig.token, "artifact_publish", status_args("Updated: now\n## Decisions\n", "e"))
        .await
        .unwrap_err();
    assert!(bad.contains("level-two headings"), "{bad}");
    assert!(
        bad.contains(&mast_proto::MANAGER_STATUS_SECTIONS.join(" | ")),
        "{bad}"
    );
    let (guidance, example) = bad.split_once("Example status document:\n").expect(&bad);
    assert!(
        guidance.contains("Fill each section from the current record"),
        "{bad}"
    );
    assert!(
        guidance.contains("`None` only where a section is genuinely empty"),
        "{bad}"
    );
    assert!(example.starts_with("Updated: <date and time>"), "{bad}");
    assert!(!example.lines().any(|line| line == "None"), "{bad}");
    let placeholder = tool(
        &rig,
        &rig.token,
        "artifact_publish",
        status_args(example, "f"),
    )
    .await
    .unwrap_err();
    assert!(
        placeholder.contains("`Updated:` placeholder"),
        "{placeholder}"
    );
    // Nothing was recorded by any refusal.
    assert!(
        rig.core
            .workspace
            .artifacts_of_space(SPACE)
            .iter()
            .all(|a| a.role.as_deref() != Some("manager-status"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hand_edit_of_the_status_file_does_not_replace_the_last_published_revision() {
    let rig = rig().await;
    rig.core
        .workspace
        .adopt_standing_role(mast_proto::StandingRoleKind::Manager, &rig.item, CHAT, &[])
        .unwrap();
    let first = publish(&rig, &rig.token, status_args(&status_document("09:00"), "s1")).await;
    assert_eq!(rig.core.artifacts.scan_external_edits(), 0);
    std::fs::write(first["storedPath"].as_str().unwrap(), "edited by hand\n").unwrap();
    assert_eq!(rig.core.artifacts.scan_external_edits(), 1);
    let row = artifact(&rig, first["artifactId"].as_str().unwrap());
    assert_eq!(row.current_revision, 2);
    assert!(row.revisions[0].manager_status.is_none());

    let read = tool(&rig, &rig.token, "briefing_read", json!({ "kind": "manager-status" }))
        .await
        .unwrap();
    let entries = read["briefings"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["revision"], 1);
    let content = entries[0]["content"].as_str().unwrap();
    assert!(content.contains("Updated: 09:00") && !content.contains("by hand"), "{content}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_stamped_manager_status_outlives_the_history_limit() {
    let rig = rig().await;
    rig.core
        .workspace
        .adopt_standing_role(mast_proto::StandingRoleKind::Manager, &rig.item, CHAT, &[])
        .unwrap();
    let first = publish(&rig, &rig.token, status_args(&status_document("09:00"), "s1")).await;
    let id = first["artifactId"].as_str().unwrap().to_owned();

    // 69 later edits by someone else push revision 1 past the history cap.
    let mut view = rig.core.workspace.artifact(&id).unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    for n in 2..=70u32 {
        view.revisions.insert(
            0,
            mast_proto::ArtifactRevision {
                id: n,
                hash: format!("{n:064x}"),
                note: "edit".into(),
                at: now + i64::from(n),
                by: mast_proto::WorkOutlineActor {
                    kind: mast_proto::WorkOutlineActorKind::User,
                    ..Default::default()
                },
                size_bytes: 1,
                ..Default::default()
            },
        );
        view.current_revision = n;
    }
    rig.core.workspace.put_artifact(&view).unwrap();
    let kept = artifact(&rig, &id);
    assert_eq!(kept.revisions[0].id, 70);
    assert!(kept.revisions.iter().any(|r| r.id == 1 && r.manager_status.is_some()));

    let read = tool(&rig, &rig.token, "briefing_read", json!({ "kind": "manager-status" }))
        .await
        .unwrap();
    let entries = read["briefings"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "{read}");
    assert_eq!(entries[0]["revision"], 1);
    assert!(entries[0]["content"].as_str().unwrap().contains("Updated: 09:00"));
}

async fn plant_status(rig: &Rig, id: &str, item: &str) {
    let role_id = mast_proto::standing_role_id(mast_proto::StandingRoleKind::Manager, item);
    let view = ArtifactView {
        id: id.into(),
        space_id: SPACE.into(),
        device_id: rig.core.device_id.clone(),
        work_item_id: Some(item.into()),
        title: "Manager status".into(),
        role: Some("manager-status".into()),
        kind: ArtifactKind::Markdown,
        current_revision: 1,
        revisions: vec![mast_proto::ArtifactRevision {
            id: 1,
            hash: format!("{:064x}", 1),
            at: 10,
            by: mast_proto::WorkOutlineActor {
                kind: mast_proto::WorkOutlineActorKind::Agent,
                chat_id: Some("gone".into()),
                ..Default::default()
            },
            manager_status: Some(mast_proto::ManagerStatusStamp { role_id, chat_id: "gone".into() }),
            ..Default::default()
        }],
        created_at: 1,
        updated_at: 1,
        ..Default::default()
    };
    rig.core.workspace.put_artifact(&view).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_nested_project_reads_its_own_status_and_never_the_enclosing_one() {
    let rig = rig().await;
    let make = |op: &str, title: &str, parent: Option<&str>| {
        let mut params = json!({ "op": "createWorkItem", "spaceId": SPACE, "title": title, "operationId": op });
        if let Some(parent) = parent {
            params["parentWorkItemId"] = json!(parent);
        }
        params
    };
    outline(&rig.client, make("op-outer", "Outer project", None)).await;
    let outer = derive_id("op-outer", roles::ITEM);
    outline(&rig.client, make("op-inner", "Inner project", Some(&outer))).await;
    let inner = derive_id("op-inner", roles::ITEM);
    outline(&rig.client, make("op-leaf", "Inner task", Some(&inner))).await;
    let leaf = derive_id("op-leaf", roles::ITEM);
    for (op, item) in [("op-mark-outer", &outer), ("op-mark-inner", &inner)] {
        outline(
            &rig.client,
            json!({ "op": "updateWorkItem", "workItemId": item, "changes": { "isProject": true },
                    "operationId": op }),
        )
        .await;
    }
    plant_status(&rig, "status-outer", &outer).await;
    plant_status(&rig, "status-inner", &inner).await;
    // LONE_CHAT works on a task inside the inner project.
    outline(
        &rig.client,
        json!({ "op": "assignChatToWorkItem", "chatId": LONE_CHAT, "workItemId": leaf,
                "operationId": "op-assign-leaf" }),
    )
    .await;

    let read = tool(&rig, &rig.lone_token, "briefing_read", json!({ "kind": "manager-status", "index": true }))
        .await
        .unwrap();
    let entries = read["briefings"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "{read}");
    assert_eq!(entries[0]["artifactId"], "status-inner");
    assert_eq!(entries[0]["workItemId"], inner.as_str());
}

fn manager_caller(rig: &Rig) -> mast_engine::artifacts::AgentCaller {
    mast_engine::artifacts::AgentCaller {
        chat_id: CHAT.into(),
        run_id: "run-1".into(),
        space_id: SPACE.into(),
        device_id: rig.core.device_id.clone(),
        work_item_id: Some(rig.item.clone()),
    }
}

fn status_publish_args(content: &str, key: &str) -> Value {
    status_args(content, key)
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_call_that_inserted_a_revision_gets_a_receipt() {
    let rig = rig().await;
    rig.core
        .workspace
        .adopt_standing_role(mast_proto::StandingRoleKind::Manager, &rig.item, CHAT, &[])
        .unwrap();
    let caller = manager_caller(&rig);
    let service = rig.core.artifacts.clone();
    let publish = |content: &str, key: &str| service.agent_publish_with_receipt(&caller, &status_publish_args(content, key)).unwrap();
    let a = status_document("09:00");
    let (reply, receipt) = publish(&a, "k1");
    assert_eq!(receipt, Some(1));
    assert_eq!(reply["revision"], 1);
    // The same key again is a replay of what was recorded: no new revision.
    let (replayed, receipt) = publish(&a, "k1");
    assert_eq!(receipt, None);
    assert_eq!(replayed["changed"], true, "the public reply is unchanged: a replay still reports changed");
    // A new key with the same bytes is an unchanged document: no new revision.
    let (_, receipt) = publish(&a, "k2");
    assert_eq!(receipt, None);
    // A new key with different bytes inserts the next revision.
    let (_, receipt) = publish(&status_document("09:05"), "k3");
    assert_eq!(receipt, Some(2));
}

#[tokio::test(flavor = "multi_thread")]
async fn handoff_after_status_ownership_check_rejects_write_and_preserves_artifact() {
    let rig = rig().await;
    rig.core.workspace.adopt_standing_role(mast_proto::StandingRoleKind::Manager, &rig.item, CHAT, &[]).unwrap();
    let caller = manager_caller(&rig);
    let (first, _) = rig.core.artifacts.agent_publish_with_receipt(
        &caller, &status_publish_args(&status_document("original"), "original"),
    ).unwrap();
    let id = first["artifactId"].as_str().unwrap();
    let original = rig.core.workspace.artifact(id).unwrap();
    let original_bytes = std::fs::read(first["storedPath"].as_str().unwrap()).unwrap();
    rig.core.workspace.reserve_standing_role_hand_off(CHAT, OTHER_CHAT, "handoff-status-race", None).unwrap();
    let workspace = rig.core.workspace.clone();
    rig.core.artifacts.set_manager_publish_hook(Some(Arc::new(move || {
        workspace.rotate_standing_role_for_chat(CHAT, OTHER_CHAT).unwrap();
    })));
    let raced = rig.core.artifacts.agent_publish_with_receipt(
        &caller, &status_publish_args(&status_document("handoff"), "handoff-status"),
    );
    rig.core.artifacts.set_manager_publish_hook(None);
    assert!(raced.is_err(), "former Manager must be rejected");
    assert_eq!(rig.core.workspace.artifact(id).unwrap(), original);
    assert_eq!(std::fs::read(first["storedPath"].as_str().unwrap()).unwrap(), original_bytes);
    let mut successor = manager_caller(&rig);
    successor.chat_id = OTHER_CHAT.into();
    let (reply, receipt) = rig.core.artifacts.agent_publish_with_receipt(
        &successor, &status_publish_args(&status_document("handoff"), "successor-status"),
    ).unwrap();
    assert_eq!(receipt, Some(2));
    assert_eq!(reply["changed"], true);
    let trusted = mast_engine::manager_status::status_artifact(&rig.core.workspace, SPACE, &rig.item).unwrap();
    assert_eq!(trusted.current_revision, 2);
    assert_eq!(trusted.current().unwrap().manager_status.as_ref().unwrap().chat_id, OTHER_CHAT);
}

#[tokio::test(flavor = "multi_thread")]
async fn manager_status_commit_holds_role_guard_through_file_and_registry_write() {
    let rig = rig().await;
    rig.core.workspace.adopt_standing_role(mast_proto::StandingRoleKind::Manager, &rig.item, CHAT, &[]).unwrap();
    rig.core.workspace.reserve_standing_role_hand_off(CHAT, OTHER_CHAT, "guarded-handoff", None).unwrap();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    let resume = std::sync::Mutex::new(resume_rx);
    rig.core.artifacts.set_manager_commit_hook(Some(Arc::new(move |stage| {
        if stage == "guarded" { entered_tx.send(()).unwrap(); resume.lock().unwrap().recv().unwrap(); }
        false
    })));
    let service = rig.core.artifacts.clone();
    let caller = manager_caller(&rig);
    let publish = std::thread::spawn(move || service.agent_publish_with_receipt(
        &caller, &status_publish_args(&status_document("guarded"), "guarded")));
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let workspace = rig.core.workspace.clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let handoff = std::thread::spawn(move || { let result = workspace.rotate_standing_role_for_chat(CHAT, OTHER_CHAT); done_tx.send(result).unwrap(); });
    assert!(done_rx.recv_timeout(Duration::from_millis(100)).is_err(), "handoff waits for guarded write");
    resume_tx.send(()).unwrap();
    let (reply, receipt) = publish.join().unwrap().unwrap();
    assert_eq!(receipt, Some(1));
    done_rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
    handoff.join().unwrap();
    rig.core.artifacts.set_manager_commit_hook(None);
    let artifact = rig.core.workspace.artifact(reply["artifactId"].as_str().unwrap()).unwrap();
    assert_eq!(artifact.current().unwrap().manager_status.as_ref().unwrap().chat_id, CHAT);
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_manager_status_registry_write_restores_previous_file_and_row() {
    let rig = rig().await;
    rig.core.workspace.adopt_standing_role(mast_proto::StandingRoleKind::Manager, &rig.item, CHAT, &[]).unwrap();
    let caller = manager_caller(&rig);
    let (first, _) = rig.core.artifacts.agent_publish_with_receipt(&caller, &status_publish_args(&status_document("before"), "before")).unwrap();
    let id = first["artifactId"].as_str().unwrap();
    let path = first["storedPath"].as_str().unwrap();
    let old = rig.core.workspace.artifact(id).unwrap();
    let old_bytes = std::fs::read(path).unwrap();
    rig.core.artifacts.set_manager_commit_hook(Some(Arc::new(|stage| stage == "before_row")));
    assert!(rig.core.artifacts.agent_publish_with_receipt(&caller, &status_publish_args(&status_document("after"), "after")).is_err());
    rig.core.artifacts.set_manager_commit_hook(None);
    assert_eq!(std::fs::read(path).unwrap(), old_bytes);
    assert_eq!(rig.core.workspace.artifact(id).unwrap(), old);
}

#[tokio::test(flavor = "multi_thread")]
async fn manager_can_attest_to_identical_unstamped_external_edit() {
    let rig = rig().await;
    rig.core.workspace.adopt_standing_role(mast_proto::StandingRoleKind::Manager, &rig.item, CHAT, &[]).unwrap();
    let caller = manager_caller(&rig);
    let (first, _) = rig.core.artifacts.agent_publish_with_receipt(
        &caller, &status_publish_args(&status_document("first"), "first"),
    ).unwrap();
    let content = status_document("external");
    std::fs::write(first["storedPath"].as_str().unwrap(), &content).unwrap();
    assert_eq!(rig.core.artifacts.scan_external_edits(), 1);
    let (reply, receipt) = rig.core.artifacts.agent_publish_with_receipt(
        &caller, &status_publish_args(&content, "attest"),
    ).unwrap();
    assert_eq!(receipt, Some(3));
    assert_eq!(reply["revision"], 3);
    let trusted = mast_engine::manager_status::status_artifact(&rig.core.workspace, SPACE, &rig.item).unwrap();
    assert_eq!(trusted.current_revision, 3);
    assert!(trusted.current().unwrap().manager_status.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_publishes_give_a_receipt_only_to_the_invocation_that_inserted() {
    let rig = rig().await;
    rig.core
        .workspace
        .adopt_standing_role(mast_proto::StandingRoleKind::Manager, &rig.item, CHAT, &[])
        .unwrap();
    let caller = manager_caller(&rig);
    let service = rig.core.artifacts.clone();
    for round in 0..40 {
        let content = status_document(&format!("same-key-{round}"));
        let key = format!("same-{round}");
        let barrier = std::sync::Barrier::new(2);
        let receipts: Vec<Option<u32>> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        service
                            .agent_publish_with_receipt(&caller, &status_publish_args(&content, &key))
                            .unwrap()
                            .1
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        // The same key, raced: exactly one invocation inserted the revision, the
        // other replayed it, and a replay never carries a receipt.
        assert_eq!(receipts.iter().filter(|r| r.is_some()).count(), 1, "round {round}: {receipts:?}");
    }
    // Different keys and different bytes, raced: both insert, each its own revision.
    let barrier = std::sync::Barrier::new(2);
    let mut receipts: Vec<Option<u32>> = std::thread::scope(|scope| {
        let handles: Vec<_> = ["x", "y"]
            .iter()
            .map(|tag| {
                let (service, caller, barrier) = (&service, &caller, &barrier);
                scope.spawn(move || {
                    barrier.wait();
                    service
                        .agent_publish_with_receipt(
                            caller,
                            &status_publish_args(&status_document(&format!("different-{tag}")), &format!("diff-{tag}")),
                        )
                        .unwrap()
                        .1
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    receipts.sort();
    assert!(receipts[0].is_some() && receipts[1].is_some() && receipts[0] != receipts[1], "{receipts:?}");
}

/// Manual publication and replay continue through the real tool path without
/// retaining reminder tracking state.
#[tokio::test(flavor = "multi_thread")]
async fn manual_status_publications_do_not_retain_reminder_tracking() {
    let rig = rig().await;
    rig.core
        .workspace
        .adopt_standing_role(mast_proto::StandingRoleKind::Manager, &rig.item, CHAT, &[])
        .unwrap();
    let tracker = rig.core.sessions.agent_tokens();
    let owes = || tracker.manager_status().owes(CHAT);
    let change = |key: &str| {
        let rig = &rig;
        let key = key.to_owned();
        async move {
            tool(rig, &rig.token, "work_outline_create_child", json!({ "title": key, "idempotencyKey": key })).await.unwrap();
        }
    };
    // Change then publish: covered.
    change("c1").await;
    assert!(!owes());
    let first = publish(&rig, &rig.token, status_args(&status_document("09:00"), "p1")).await;
    assert_eq!(first["revision"], 1);
    assert!(!owes(), "a publish after the change covers it");
    // Publish then change: the checkpoint does not cover the later change.
    change("c2").await;
    assert!(!owes());
    // A replay of the earlier publish returns its old revision: not a new checkpoint.
    let replay = publish(&rig, &rig.token, status_args(&status_document("09:00"), "p1")).await;
    assert_eq!(replay["revision"], 1);
    assert!(!owes(), "a replay creates no tracking state");
    // An unchanged document under a new key records nothing: still owed.
    publish(&rig, &rig.token, status_args(&status_document("09:00"), "p2")).await;
    assert!(!owes(), "an unchanged document creates no tracking state");
    // A genuinely new revision does.
    let third = publish(&rig, &rig.token, status_args(&status_document("09:10"), "p3")).await;
    assert_eq!(third["revision"], 2);
    assert!(!owes());
    // One update covers several changes.
    change("c3").await;
    change("c4").await;
    change("c5").await;
    publish(&rig, &rig.token, status_args(&status_document("09:20"), "p4")).await;
    assert!(!owes(), "one update covered three changes");
}

const WORKER_PLAN: &str = "# Release plan\n\nintro that every task shares\n\n## Subsystem contracts\nCONTRACT-1: ids stay stable.\n\n## Task W3-T4 · packets\nOwned: crates/engine.\n\n### Acceptance\nAC-1 packets are cache ordered.\n\n## Task W3-T5 · merge queue\nSIBLING-ONLY text. filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler filler \n";

/// A leaf worker (parented, required report, Implementer) on its own item.
async fn worker_rig() -> (Rig, String) {
    let mut rig = rig().await;
    outline(
        &rig.client,
        json!({ "op": "createWorkItem", "spaceId": SPACE, "title": "W3-T4 · packets",
                "operationId": "op-worker-item" }),
    )
    .await;
    let item = derive_id("op-worker-item", roles::ITEM);
    outline(
        &rig.client,
        json!({ "op": "updateWorkItem", "workItemId": item, "operationId": "op-worker-spec",
                "changes": { "taskSpec": { "goal": "packets", "requiredReport": true,
                    "ownedPaths": ["crates/engine/src/context_slice.rs"],
                    "taskClass": { "role": "implementer" } } } }),
    )
    .await;
    mutate(
        &rig.client,
        json!({ "op": "createChat", "chatId": "chat-worker", "spaceId": SPACE,
                "deviceId": rig.core.device_id, "parentChatId": CHAT,
                "cwd": rig.worktree.to_string_lossy() }),
    )
    .await;
    outline(
        &rig.client,
        json!({ "op": "assignChatToWorkItem", "chatId": "chat-worker", "workItemId": item,
                "operationId": "op-worker-assign" }),
    )
    .await;
    let lease = rig.core.sessions.agent_tokens().mint("chat-worker", "run-w", SPACE, &rig.core.device_id);
    let token = lease.token().to_owned();
    rig._leases.push(lease);
    let plan = rig.worktree.join("worker-plan.md");
    std::fs::write(&plan, WORKER_PLAN).unwrap();
    publish(
        &rig,
        &token,
        json!({ "path": plan.to_string_lossy(), "title": "Worker plan", "role": "plan",
                "note": "n", "pinAsPlan": true, "idempotencyKey": "worker-plan" }),
    )
    .await;
    (rig, token)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_leaf_workers_get_plan_is_its_local_cache_ordered_packet() {
    let (rig, token) = worker_rig().await;
    let reply = tool(&rig, &token, "artifact_get_plan", json!({})).await.unwrap();
    assert_eq!(reply["scope"], "worker-packet");
    assert!(reply.get("content").is_none() && reply.get("plan").is_none(), "{reply}");
    assert_eq!(reply["taskAnchor"], "task-w3-t4-packets");
    let packet = reply["packet"].as_str().unwrap();
    let positions: Vec<usize> = [
        "[1. ROLE PROMPT & TOOL SCHEMAS]",
        "[2. FROZEN SPEC & SUBSYSTEM CONTRACTS]",
        "[3. VERIFIED PROJECT MEMORY RULES]",
        "[4. TASK SLICE]",
    ]
    .iter()
    .map(|header| packet.find(header).unwrap_or_else(|| panic!("{header} in {packet}")))
    .collect();
    assert!(positions.windows(2).all(|w| w[0] < w[1]), "{packet}");
    assert!(packet.contains("CONTRACT-1") && packet.contains("AC-1"), "{packet}");
    assert!(!packet.contains("SIBLING-ONLY") && !packet.contains("intro that every task"), "{packet}");
    assert!(reply["packetTokens"].as_u64().unwrap() <= 6_000);
    assert_eq!(reply["tier"], "tier2");
    assert!(reply["prefixHash"].as_str().unwrap().len() == 16);
    // The rest of the plan reply is intact.
    assert_eq!(reply["title"], "Worker plan");
    assert_eq!(reply["revision"], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tier1_budget_refuses_an_oversized_packet_with_an_outline() {
    let (rig, token) = worker_rig().await;
    outline(
        &rig.client,
        json!({ "op": "updateWorkItem", "operationId": "op-worker-budget",
                "workItemId": derive_id("op-worker-item", roles::ITEM),
                "changes": { "taskSpec": { "goal": "packets", "requiredReport": true,
                    "contextBudget": { "launchTokens": 3000 },
                    "taskClass": { "role": "implementer" } } } }),
    )
    .await;
    let reply = tool(&rig, &token, "artifact_get_plan", json!({})).await.unwrap();
    assert_eq!(reply["tier"], "tier1");
    let packet = reply["packet"].as_str().unwrap();
    assert!(packet.contains("Run git diff --stat before git diff."));
    assert!(packet.contains("Ask your parent for a fresh chat before taking on a different item."));
    let tokens = reply["packetTokens"].as_u64().unwrap();
    assert_eq!(tokens, packet.len().div_ceil(4) as u64);
    eprintln!("Representative Tier-1 packet: {} bytes, {tokens} estimated tokens", packet.len());
    assert!(packet.contains("If a subagent tool is available, use an Explore subagent on Haiku"));

    let big = format!("{}\n## Task W3-T4 · packets\n{}\n", WORKER_PLAN.split("## Task W3-T4").next().unwrap(), "x ".repeat(8_000));
    let path = rig.worktree.join("worker-plan.md");
    std::fs::write(&path, big).unwrap();
    publish(
        &rig,
        &token,
        json!({ "path": path.to_string_lossy(), "title": "Worker plan", "role": "plan",
                "note": "big", "pinAsPlan": true, "idempotencyKey": "worker-plan-big" }),
    )
    .await;
    let reply = tool(&rig, &token, "artifact_get_plan", json!({})).await.unwrap();
    assert!(reply["packet"].is_null(), "{reply}");
    assert_eq!(reply["packetOverBudget"]["capTokens"], 3000);
    assert!(reply["packetOverBudget"]["estimatedTokens"].as_u64().unwrap() > 3000);
    assert!(reply["note"].as_str().unwrap().starts_with("PacketOverBudget"), "{reply}");
    assert!(reply["outline"].as_array().unwrap().len() >= 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn parentless_and_interactive_chats_get_the_plan_byte_for_byte() {
    // The parentless chat has no catalog role, so it reads the whole plan.
    let (rig, token) = worker_rig().await;
    let plan = rig.worktree.join("plain.md");
    std::fs::write(&plan, WORKER_PLAN).unwrap();
    publish(
        &rig,
        &rig.token,
        json!({ "path": plan.to_string_lossy(), "title": "Plain", "role": "plan",
                "note": "n", "pinAsPlan": true, "idempotencyKey": "plain" }),
    )
    .await;
    let whole = tool(&rig, &rig.token, "artifact_get_plan", json!({})).await.unwrap();
    assert_eq!(whole["content"].as_str().unwrap(), WORKER_PLAN);
    assert!(whole.get("packet").is_none() && whole.get("scope").is_none());

    // A parented chat with a Tier-1 budget is interactive without a required report.
    outline(
        &rig.client,
        json!({ "op": "updateWorkItem", "operationId": "op-interactive-budget",
                "workItemId": derive_id("op-worker-item", roles::ITEM),
                "changes": { "taskSpec": { "goal": "packets", "requiredReport": false,
                    "contextBudget": { "launchTokens": 3000 },
                    "taskClass": { "role": "implementer" } } } }),
    )
    .await;
    let whole = tool(&rig, &token, "artifact_get_plan", json!({})).await.unwrap();
    assert_eq!(whole["content"].as_str().unwrap(), WORKER_PLAN);
    assert!(whole.get("packet").is_none() && whole.get("scope").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn context_read_slice_returns_heading_bounded_text_of_the_callers_own_plan() {
    let (rig, token) = worker_rig().await;
    let reply = tool(
        &rig,
        &token,
        "context_read_slice",
        json!({ "target": "plan#task-w3-t4", "reason": "need the acceptance list" }),
    )
    .await
    .unwrap();
    let text = reply["text"].as_str().unwrap();
    assert!(text.starts_with("## Task W3-T4") && text.contains("AC-1"), "{reply}");
    assert!(!text.contains("SIBLING-ONLY"));
    assert_eq!(reply["truncated"], false);
    assert!(reply["replayId"].as_str().unwrap().starts_with("cs_"));
    let again = tool(
        &rig,
        &token,
        "context_read_slice",
        json!({ "target": "plan#task-w3-t4", "reason": "again", "maxTokens": 2000 }),
    )
    .await
    .unwrap();
    assert_eq!(again["replayId"], reply["replayId"]);
    // A small budget cuts at the next heading and says where to continue.
    let cut = tool(
        &rig,
        &token,
        "context_read_slice",
        json!({ "target": "plan", "reason": "outline", "maxTokens": 100 }),
    )
    .await
    .unwrap();
    assert_eq!(cut["truncated"], true);
    assert!(cut["nextAnchor"].is_string(), "{cut}");
    // Bad input is refused; only the plan can be named.
    for arguments in [
        json!({ "target": "plan", "reason": "" }),
        json!({ "target": "file:/etc/passwd", "reason": "x" }),
        json!({ "target": "plan#nope", "reason": "x" }),
    ] {
        assert!(tool(&rig, &token, "context_read_slice", arguments).await.is_err());
    }
    // Another item's chat has no plan to read.
    assert!(
        tool(&rig, &rig.other_token, "context_read_slice", json!({ "target": "plan", "reason": "x" }))
            .await
            .is_err()
    );
}

fn write_space_profile(rig: &Rig, agents: &str) {
    let dir = rig.space_path.join(".mast");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("AGENTS.md"), agents).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_space_profile_heads_the_worker_packet_and_reports_what_it_left_out() {
    let (rig, token) = worker_rig().await;
    write_space_profile(
        &rig,
        "# Space Rules\n<!-- mast: priority=high -->\nKeep commits small.\n\n## Reviewer Notes\n<!-- mast: roles=reviewer -->\nOnly for reviewers.\n\n## Tier Three Only\n<!-- mast: tiers=3 -->\nBig-model guidance.\n",
    );
    let usage = rig.core.sessions.token_usage().unwrap();
    let request = serde_json::from_value(json!({
        "prompt": "Read the plan", "cwd": rig.worktree, "sandbox": "workspace-write"
    })).unwrap();
    usage.begin("chat-worker", "run-w", &request, "worker");
    let reply = tool(&rig, &token, "artifact_get_plan", json!({})).await.unwrap();
    let packet = reply["packet"].as_str().unwrap();
    assert!(packet.contains("Keep commits small."), "{packet}");
    assert!(!packet.contains("Only for reviewers.") && !packet.contains("Big-model guidance."), "{packet}");
    assert!(reply["profileTokens"].as_u64().unwrap() > 0, "{reply}");
    // Only the tier omission is listed; another role's section is not.
    let dropped: Vec<&str> = reply["profileDropped"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
    assert_eq!(dropped, ["Tier Three Only"], "{reply}");
    let rows = reply["profileSections"].as_array().unwrap();
    assert!(rows.iter().any(|r| r["label"] == "Space Rules" && r["stage"] == "kept" && r["bytes"].as_u64().unwrap() > 0), "{rows:?}");
    assert!(rows.iter().any(|r| r["id"] == "context_profile:total"), "{rows:?}");
    assert!(reply.get("profileOverCap").is_none() && reply.get("profileDiagnostics").is_none(), "{reply}");
    // Snapshot waits for the asynchronous usage writer.
    usage.snapshot(&mast_proto::token_usage::TokenUsageQuery::default()).unwrap();
    let db = rusqlite::Connection::open(rig.store_root.join("token-usage.sqlite3")).unwrap();
    let stored: (u64, String) = db.query_row(
        "SELECT bytes, stage FROM diagnostics WHERE turn_id = 'run-w:0'
         AND category = 'context_profile' AND label = 'Space Rules'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    let reply_row = rows.iter().find(|row| row["label"] == "Space Rules").unwrap();
    assert_eq!(stored, (reply_row["bytes"].as_u64().unwrap(), "kept".into()));
}

#[tokio::test(flavor = "multi_thread")]
async fn profile_recompile_replaces_only_the_current_turn_and_dedupes_retries() {
    let (rig, token) = worker_rig().await;
    let usage = rig.core.sessions.token_usage().unwrap();
    let request = serde_json::from_value(json!({
        "prompt": "Read the plan", "cwd": rig.worktree, "sandbox": "workspace-write"
    })).unwrap();
    usage.begin("chat-worker", "run-w", &request, "worker");
    let db = rusqlite::Connection::open(rig.store_root.join("token-usage.sqlite3")).unwrap();
    let read_rows = |turn: &str| {
        usage.snapshot(&mast_proto::token_usage::TokenUsageQuery::default()).unwrap();
        let mut statement = db.prepare(
            "SELECT d.source, d.label, d.stage, d.bytes, a.agent_type FROM diagnostics d
             LEFT JOIN usage_agents a ON a.turn_id = d.turn_id AND a.source = d.source
                 AND a.kind = d.category || ':' || d.stage
             WHERE d.turn_id = ?1 AND d.category = 'context_profile'
                 AND d.source <> 'context_profile:total' ORDER BY d.label",
        ).unwrap();
        statement.query_map([turn], |row| Ok((
            row.get::<_, String>(0)?, row.get::<_, String>(1)?,
            row.get::<_, String>(2)?, row.get::<_, u64>(3)?, row.get::<_, String>(4)?,
        ))).unwrap().collect::<Result<Vec<_>, _>>().unwrap()
    };
    write_space_profile(&rig, "# C++\nC++ guidance.\n\n## C#\nC# guidance.\n");
    tool(&rig, &token, "artifact_get_plan", json!({})).await.unwrap();
    let initial = read_rows("run-w:0");
    assert_eq!(initial.iter().map(|(_, label, stage, _, _)| (label.as_str(), stage.as_str()))
        .collect::<Vec<_>>(), [("C#", "kept"), ("C++", "kept")]);
    assert_ne!(initial[0].0, initial[1].0);

    use mast_proto::{AgentEvent, DoneStatus};
    usage.observe("chat-worker", &AgentEvent::Done {
        status: DoneStatus::Completed, result: None, error: None, session_id: None,
    });
    usage.observe("chat-worker", &AgentEvent::Steered {
        assistant_message_id: None, next_assistant_message_id: None,
    });
    tool(&rig, &token, "artifact_get_plan", json!({})).await.unwrap();
    assert_eq!(read_rows("run-w:1"), initial);

    write_space_profile(&rig, "# C++\n<!-- mast: tiers=3 -->\nOnly for tier three.\n\n## Rust\nRust guidance.\n");
    tool(&rig, &token, "artifact_get_plan", json!({})).await.unwrap();
    let updated = read_rows("run-w:1");
    assert_eq!(updated.len(), 2);
    assert_eq!(updated[0], (
        initial[1].0.clone(), "C++".into(), "dropped:otherTier".into(), 0, initial[1].4.clone(),
    ));
    assert_eq!((updated[1].1.as_str(), updated[1].2.as_str()), ("Rust", "kept"));
    tool(&rig, &token, "artifact_get_plan", json!({})).await.unwrap();
    assert_eq!(read_rows("run-w:1"), updated);

    write_space_profile(&rig, "");
    tool(&rig, &token, "artifact_get_plan", json!({})).await.unwrap();
    assert!(read_rows("run-w:1").is_empty());
    assert_eq!(read_rows("run-w:0"), initial);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bad_tag_and_bad_toml_are_reported_not_silent() {
    let (rig, token) = worker_rig().await;
    write_space_profile(&rig, "# Space Rules\n<!-- mast: priority=urgent -->\nKeep commits small.\n");
    std::fs::write(rig.space_path.join(".mast/context.toml"), "[profile.default\nbudget_tokens = ").unwrap();
    let reply = tool(&rig, &token, "artifact_get_plan", json!({})).await.unwrap();
    let problems = reply["profileDiagnostics"].as_array().expect("diagnostics in the reply");
    assert!(problems.len() >= 2, "{problems:?}");
    assert!(problems.iter().any(|p| p["file"].as_str().unwrap_or("").ends_with("context.toml")), "{problems:?}");
    assert!(reply["packet"].is_string(), "a bad profile never fails the launch");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_oversized_profile_slice_is_left_out_and_the_reply_says_so() {
    let (rig, token) = worker_rig().await;
    let big = "word ".repeat(10_000);
    write_space_profile(&rig, &format!("# Space Rules\n<!-- mast: priority=high -->\n{big}\n"));
    let reply = tool(&rig, &token, "artifact_get_plan", json!({})).await.unwrap();
    assert_eq!(reply["profileOverCap"], true, "{reply}");
    assert_eq!(reply["profileTokens"], 0);
    assert!(reply["profileNote"].as_str().unwrap().contains("Space Rules"), "{reply}");
    let packet = reply["packet"].as_str().expect("the packet still builds without the slice");
    assert!(!packet.contains("word word word"), "the slice is not in the packet");
    // Still reachable by name.
    let section = tool(&rig, &token, "context_read_slice", json!({ "target": "agents:Space Rules", "reason": "need it" }))
        .await
        .unwrap();
    assert!(section["text"].as_str().unwrap().starts_with("# Space Rules"), "{section}");
}

#[tokio::test(flavor = "multi_thread")]
async fn context_read_slice_lists_and_reads_agents_sections() {
    let (rig, token) = worker_rig().await;
    write_space_profile(&rig, "# Space Rules\nKeep commits small.\n\n## Build Slots\nOne job per slot.\n");
    let list = tool(&rig, &token, "context_read_slice", json!({ "target": "agents", "reason": "what is there" }))
        .await
        .unwrap();
    let text = list["text"].as_str().unwrap();
    assert!(text.contains("Space Rules") && text.contains("Build Slots"), "{list}");
    let one = tool(&rig, &token, "context_read_slice", json!({ "target": "agents:Build Slots", "reason": "slots" }))
        .await
        .unwrap();
    assert!(one["text"].as_str().unwrap().contains("One job per slot."), "{one}");
    assert!(one["replayId"].as_str().unwrap().starts_with("cs_"), "{one}");
    assert!(tool(&rig, &token, "context_read_slice", json!({ "target": "agents:Nope", "reason": "x" })).await.is_err());
}

/// The worker rig with the plan replaced by the structured example plan
/// (kind `plan`, JSON) and its item retitled after ticket T2.
async fn json_plan_worker() -> (Rig, String, String) {
    let (rig, token) = worker_rig().await;
    let item = derive_id("op-worker-item", roles::ITEM);
    outline(
        &rig.client,
        json!({ "op": "updateWorkItem", "workItemId": item, "operationId": "op-worker-retitle",
                "changes": { "title": "T2 · Order history improvement 2" } }),
    )
    .await;
    let path = rig.worktree.join("worker-plan.json");
    std::fs::write(&path, include_str!("../../../docs/artifact-kit/plan-example.json")).unwrap();
    let published = publish(
        &rig,
        &token,
        json!({ "path": path.to_string_lossy(), "title": "Structured worker plan", "kind": "plan",
                "role": "plan", "pinAsPlan": true, "idempotencyKey": "worker-json-plan" }),
    )
    .await;
    let id = published["artifactId"].as_str().unwrap().to_owned();
    (rig, token, id)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_leaf_workers_json_plan_is_cut_to_its_ticket_and_the_plan_contracts() {
    let (rig, token, id) = json_plan_worker().await;
    let reply = tool(&rig, &token, "artifact_get_plan", json!({})).await.unwrap();
    assert_eq!(reply["artifactId"], id);
    assert_eq!(reply["scope"], "worker-packet", "{reply}");
    assert!(reply.get("plan").is_none() && reply.get("content").is_none(), "{reply}");
    assert_eq!(reply["taskAnchor"], "t2-order-history-improvement-2-with-a-descriptive-title");
    let packet = reply["packet"].as_str().unwrap();
    assert!(packet.contains("## T2 · Order history improvement 2 with a descriptive title"), "{packet}");
    assert!(packet.contains("### Goal"), "{packet}");
    assert!(!packet.contains("## T3 · ") && !packet.contains("## T1 · "), "only its own ticket: {packet}");
    assert!(packet.contains("### ") && packet.contains("Events"), "plan contracts are layer 2: {packet}");
    // Layer 1 is the shared worker role prompt and tool list, not empty.
    assert!(packet.contains("Mast runs coding agents in Space chats."), "{packet}");
    assert!(packet.contains("Your tools (their schemas are in your tool list): whoami, get_chat"), "{packet}");
    assert!(reply["packetTokens"].as_u64().unwrap() <= 6_000);

    // The slice tool reads the same structure.
    let slice = tool(
        &rig,
        &token,
        "context_read_slice",
        json!({ "target": "plan#t2", "reason": "need my ticket" }),
    )
    .await
    .unwrap();
    assert!(slice["text"].as_str().unwrap().starts_with("## T2 · "), "{slice}");
    assert!(!slice["text"].as_str().unwrap().contains("## T3 · "));
    let contracts = tool(
        &rig,
        &token,
        "context_read_slice",
        json!({ "target": "plan#contracts", "reason": "contracts" }),
    )
    .await
    .unwrap();
    assert!(contracts["text"].as_str().unwrap().contains("Events"), "{contracts}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plan_without_sections_is_returned_whole_with_a_note() {
    let (rig, token) = worker_rig().await;
    // An invalid structured plan is refused at publish, so use an HTML fragment.
    let html = rig.worktree.join("plan.fragment.html");
    std::fs::write(&html, "<h1>Plan</h1><p>Do the work.</p>").unwrap();
    publish(
        &rig,
        &token,
        json!({ "path": html.to_string_lossy(), "title": "Html worker plan", "role": "plan",
                "kind": "html-fragment", "note": "n", "pinAsPlan": true, "idempotencyKey": "worker-html-plan" }),
    )
    .await;
    let reply = tool(&rig, &token, "artifact_get_plan", json!({})).await.unwrap();
    assert_eq!(reply["scope"], "full-plan", "{reply}");
    assert!(reply["content"].as_str().unwrap().contains("Do the work."));
    assert!(reply["note"].as_str().unwrap().contains("whole plan is returned"), "{reply}");
    assert!(reply.get("packet").is_none());
    // A section target has nothing to cut; the bare target reads the raw text.
    assert!(
        tool(&rig, &token, "context_read_slice", json!({ "target": "plan#x", "reason": "x" }))
            .await
            .is_err()
    );
    let raw = tool(&rig, &token, "context_read_slice", json!({ "target": "plan", "reason": "x" }))
        .await
        .unwrap();
    assert!(raw["text"].as_str().unwrap().contains("Do the work."));
    assert!(raw["note"].as_str().unwrap().contains("no sections"), "{raw}");
}

#[tokio::test(flavor = "multi_thread")]
async fn project_memory_rules_and_instructions_reach_the_worker_packet() {
    let (rig, token) = worker_rig().await;
    let item = derive_id("op-worker-item", roles::ITEM);
    outline(
        &rig.client,
        json!({ "op": "updateWorkItem", "workItemId": item, "operationId": "op-worker-project",
                "changes": { "isProject": true } }),
    )
    .await;
    outline(
        &rig.client,
        json!({ "op": "createWorkItemInstruction", "spaceId": SPACE,
                "scope": { "type": "workItem", "workItemId": item },
                "text": "Keep commits small.", "operationId": "op-worker-instruction" }),
    )
    .await;
    let first = tool(&rig, &token, "artifact_get_plan", json!({})).await.unwrap();
    assert_eq!(first["memoryRuleIds"], json!([]), "no project-memory.md yet: {first}");
    // The file sits in the project item's artifact folder, beside its plan.
    let stored = std::path::PathBuf::from(first["storedPath"].as_str().unwrap());
    let folder = if stored.is_absolute() { stored.parent().unwrap().to_path_buf() } else { rig.space_path.join(stored.parent().unwrap()) };
    std::fs::write(
        folder.join("project-memory.md"),
        "# Rules\n- PM-1 [crates/engine/**]: never block the runtime (verified by abc123)\n- PM-2 [crates/ui/**]: not for this task\n",
    )
    .unwrap();
    let reply = tool(&rig, &token, "artifact_get_plan", json!({})).await.unwrap();
    assert_eq!(reply["memoryRuleIds"], json!(["PM-1"]), "{reply}");
    let packet = reply["packet"].as_str().unwrap();
    assert!(packet.contains("PM-1 [crates/engine/**]: never block the runtime (verified by abc123)"), "{packet}");
    assert!(!packet.contains("PM-2"));
    assert!(packet.contains("Keep commits small."), "{packet}");
    assert!(packet.contains("<mast_work_outline_instructions "), "{packet}");
    // Layers 1-3 are the cached prefix: the instructions come before the rules.
    assert!(packet.find("Keep commits small.").unwrap() < packet.find("PM-1").unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_revision_tells_the_publish_hook_and_an_unchanged_one_does_not() {
    let rig = rig().await;
    let seen = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
    let sink = seen.clone();
    rig.core.artifacts.set_revision_published_hook(Some(Arc::new(move |id, hash| {
        sink.lock().unwrap().push((id.to_owned(), hash.to_owned()));
    })));
    let source = rig.worktree.join("work/doc.md");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    let args = |key: &str| json!({ "path": "work/doc.md", "title": "Doc", "idempotencyKey": key });
    std::fs::write(&source, "# v1\n").unwrap();
    let first = publish(&rig, &rig.token, args("k1")).await;
    let id = first["artifactId"].as_str().unwrap().to_owned();
    publish(&rig, &rig.token, args("k2")).await; // same content: no new revision
    std::fs::write(&source, "# v2\n").unwrap();
    publish(&rig, &rig.token, args("k3")).await;
    let seen = seen.lock().unwrap().clone();
    let row = artifact(&rig, &id);
    assert_eq!(row.revisions.len(), 2);
    let expected: Vec<_> = row.revisions.iter().rev().map(|r| (id.clone(), r.hash.clone())).collect();
    assert_eq!(seen, expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_parent_item_chat_reads_a_child_items_sheet_decisions() {
    let rig = rig().await;
    outline(&rig.client, json!({ "op": "createWorkItem", "spaceId": SPACE, "title": "Child spec",
        "parentWorkItemId": rig.item, "operationId": "op-sheet-child" })).await;
    let child = derive_id("op-sheet-child", roles::ITEM);
    outline(&rig.client, json!({"op":"assignChatToWorkItem", "chatId":OTHER_CHAT, "workItemId":child, "operationId":"assign-sheet-child"})).await;
    let path = rig.worktree.join("child-sheet.json");
    std::fs::write(&path, OPTION_SHEET).unwrap();
    let published = publish(&rig, &rig.other_token, json!({"path": path, "title": "Child sheet", "kind": "decision-sheet", "note": "test", "idempotencyKey": "child-sheet"})).await;
    let id = published["artifactId"].as_str().unwrap();
    assert_eq!(artifact(&rig, id).work_item_id.as_deref(), Some(child.as_str()));
    rig.client.call(methods::ARTIFACT_SUBMIT_SHEET_DECISIONS, json!({"artifactId": id, "revision": 1, "decisions": [{"rowId":"D-2", "outcome":"decided"}]})).await.unwrap();
    let parent = tool(&rig, &rig.token, "artifact_get_decisions", json!({"artifactId": id})).await.unwrap();
    assert_eq!(parent["decisions"][0]["rowId"], "D-2");
    let own = tool(&rig, &rig.other_token, "artifact_get_decisions", json!({"artifactId": id})).await.unwrap();
    assert_eq!(own["decisions"][0]["rowId"], "D-2");
}
