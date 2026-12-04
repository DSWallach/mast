//! Registry snapshot save measurement on a real-size registry. Self-contained
//! (only APIs that also exist before the save-churn fix), so the same file
//! measures main and the fix.

use std::sync::Arc;
use std::time::Duration;

use super::{WorkspaceHost, WorkspaceHostConfig};
use mast_sync::DocsStore;

fn config() -> WorkspaceHostConfig {
    WorkspaceHostConfig {
        device_id: "test-device".into(),
        device_name: "Test device".into(),
        platform: "linux".into(),
        org_id: "test-org".into(),
        user_id: "test-user".into(),
        edge: None,
    }
}

fn session(chat: &str, status: mast_proto::SessionStatus) -> mast_proto::Session {
    mast_proto::Session {
        chat_id: chat.into(),
        device_id: "test-device".into(),
        status,
        started_at: None,
        updated_at: chrono::Utc::now(),
        last_completed_turn: None,
        awaiting_input: None,
        last_turn_tool_failures: None,
        todo_progress: None,
        job_wait: None,
    }
}

/// Same stream as `snapshot_save_tests::laptop_stream`.
fn laptop_stream(span: Duration) -> Vec<Duration> {
    let mut changes = Vec::new();
    for chat in 0..12u64 {
        let mut at = Duration::from_millis(chat * 830);
        while at < span {
            changes.push(at);
            at += Duration::from_secs(10);
        }
    }
    let mut at = Duration::from_millis(300);
    while at < span {
        changes.push(at);
        at += Duration::from_secs(7);
    }
    changes.sort();
    changes
}

/// Saves and disk writes per minute for a live host fed the laptop stream in
/// real time. Set `MAST_REGISTRY_BENCH_SNAPSHOT` to a registry1 snapshot
/// file (otherwise ~29 MB of synthetic rows), `MAST_REGISTRY_BENCH_SECS` for
/// the run length (default 90).
///
/// `cargo nextest run -p mast-engine --run-ignored only registry_snapshot_bench --no-capture`
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "measurement; run by hand"]
async fn registry_snapshot_bench() {
    let secs: u64 = std::env::var("MAST_REGISTRY_BENCH_SECS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(90);
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(DocsStore::open(dir.path()).unwrap());
    let seed = match std::env::var("MAST_REGISTRY_BENCH_SNAPSHOT") {
        Ok(path) => {
            let bytes = std::fs::read(path).unwrap();
            // Re-key to this host's device so `open` takes it as its own.
            let mut state: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            state["deviceId"] = "test-device".into();
            serde_json::to_vec(&state).unwrap()
        }
        Err(_) => {
            let mut doc = mast_doc::RegistryDoc::new("test-device");
            let filler = "x".repeat(2_000);
            for index in 0..13_000 {
                let mut row = session(&format!("seed-{index}"), mast_proto::SessionStatus::Idle);
                row.last_completed_turn = Some(filler.clone());
                doc.upsert_session(&row).unwrap();
            }
            doc.settle_pending_locally();
            doc.to_bytes().unwrap()
        }
    };
    store.save_snapshot(mast_doc::REGISTRY_DOC_ID, &seed).unwrap();
    let host = Arc::new(WorkspaceHost::open(store, config()).unwrap());
    eprintln!("bench: registry snapshot {:.1} MB", seed.len() as f64 / 1e6);

    // Encode cost under the registry lock, as the save path pays it.
    let encode = {
        let started = std::time::Instant::now();
        let bytes = host.inner.reg.lock().unwrap().to_bytes().unwrap();
        (started.elapsed(), bytes.len())
    };
    eprintln!("bench: one encode {:?} ({} bytes)", encode.0, encode.1);

    let io_written = || -> u64 {
        std::fs::read_to_string("/proc/self/io")
            .ok()
            .and_then(|io| {
                io.lines()
                    .find_map(|line| line.strip_prefix("wchar: ").map(str::to_owned))
            })
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or(0)
    };
    let changes = laptop_stream(Duration::from_secs(secs));
    let before_io = io_written();
    let start = std::time::Instant::now();
    let mut max_call = Duration::ZERO;
    for (index, offset) in changes.iter().enumerate() {
        if let Some(wait) = offset.checked_sub(start.elapsed()) {
            tokio::time::sleep(wait).await;
        }
        let host = host.clone();
        let chat = format!("chat-{}", index % 13);
        let took = tokio::task::spawn_blocking(move || {
            let started = std::time::Instant::now();
            host.record_session(&session(&chat, mast_proto::SessionStatus::Working));
            started.elapsed()
        })
        .await
        .unwrap();
        max_call = max_call.max(took);
    }
    let elapsed = start.elapsed();
    let bytes = io_written().saturating_sub(before_io);
    let minutes = elapsed.as_secs_f64() / 60.0;
    eprintln!(
        "bench: {} changes in {:.0} s; wrote {:.1} MB ({:.2} MB/s, ~{:.1} snapshot saves/min); slowest record_session {:?}",
        changes.len(),
        elapsed.as_secs_f64(),
        bytes as f64 / 1e6,
        bytes as f64 / 1e6 / elapsed.as_secs_f64(),
        bytes as f64 / seed.len() as f64 / minutes,
        max_call,
    );
}
