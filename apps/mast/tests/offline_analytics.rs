#![cfg(unix)]
#![allow(clippy::disallowed_methods)] // The integration test invokes the built CLI.
#[path = "../../../test_support/isolation.rs"]
mod test_isolation;

use mast_engine::{EngineCore, EngineProfile, HarnessRegistry, analytics::bundle};
use std::{fs, process::Command, sync::Arc};

#[tokio::test(flavor = "multi_thread")]
async fn analytics_export_uses_the_local_snapshot_without_starting_mast() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let core = EngineCore::assemble_with_profile(
        EngineProfile::local(&data).unwrap(),
        Arc::new(HarnessRegistry::new()),
        mast_proto::HarnessId::Mock,
        None,
    )
    .unwrap();
    core.workspace
        .create_space(
            "fixture-space",
            &core.device_id,
            root.path().to_str().unwrap(),
            None,
            false,
        )
        .unwrap();
    core.workspace
        .create_chat("fixture-chat", Some("fixture-space"), None, None, None)
        .unwrap();
    core.workspace.persist_registry_now().unwrap();
    let device_id = core.device_id.clone();
    drop(core);

    // A child that tries to discover a provider executable cannot find one.
    let output = root.path().join("bundle");
    let result = Command::new(env!("CARGO_BIN_EXE_mast"))
        .args(["analytics", "export", "--output"])
        .arg(&output)
        .current_dir(root.path())
        .env_clear()
        .env("HOME", root.path())
        .env("PATH", root.path())
        .env("MAST_DATA_DIR", &data)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let bundle = bundle::read(&output).unwrap();
    assert_eq!(bundle.manifest.instance_id, device_id);
    assert!(
        bundle
            .snapshot
            .chats
            .iter()
            .any(|chat| chat.id == "fixture-chat")
    );
    assert!(!data.join("logs").exists());
    assert_eq!(
        fs::read_to_string(data.join("device-id")).unwrap().trim(),
        device_id
    );
}
