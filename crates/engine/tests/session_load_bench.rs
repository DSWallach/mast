//! Engine CPU under many live sessions (`#[ignore]`; its own test target so it
//! builds under the `installed` profile, like `swr_bench`). It builds a
//! laptop-sized registry, either a copy of a real one
//! (`MAST_LOAD_REGISTRY=<registry1 snapshot JSON>`) or a synthetic one. It
//! then runs a set of chats with a streaming harness, which exercises the
//! real heartbeat, message and transcript path. MCP clients sit in
//! `wait_for_turn` or loop over tool calls across a real WebSocket. Each
//! phase prints engine CPU (the process minus the client threads), tool
//! latency, and the `perf_probe` table: registry lock sites, spans and RPC
//! methods.
//!
//! Run (desktop):
//! `MAST_ALLOW_SHARED_PROCESS_ENV_TESTS=1 cargo test -p mast-engine --profile installed --test session_load_bench -- --ignored --nocapture`
//!
//! Knobs: `MAST_LOAD_LIVE` (25 chats running turns), `MAST_LOAD_WAITERS`
//! (8 `wait_for_turn` clients), `MAST_LOAD_WATCHERS` (2 GUI-like
//! WatchChats + WatchSessions subscribers), `MAST_LOAD_CALLERS` (25), `MAST_LOAD_PHASE_SECS` (40),
//! `MAST_LOAD_TICK_MS` (100: one text delta per tick per chat),
//! `MAST_LOAD_CHATS` (1373, synthetic only), `MAST_LOAD_PHASES`
//! (comma list of idle,traffic,waiters,callers,callers_only),
//! `MAST_LOAD_EXTERNAL_RUNS=1` (start the external-runs poller; real `gh`).
//! Hand-off load (off by default): `MAST_LOAD_COORDINATORS` role-less
//! coordinators past their limit with live workers, their last turn complete
//! and held at the quiet point by a running command, in a Space with
//! `MAST_LOAD_ITEMS` (400) work items and `MAST_LOAD_DIRECTIVES` directives.
//! The probe table then shows `handoff.pass.*` and the deferral memo counts.

#![allow(clippy::disallowed_methods)] // spawn sites here are tests

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use mast_engine::{EngineCore, EngineProfile, HarnessRegistry, perf_probe};
use mast_harness::{Harness, HarnessError, RunControls};
use mast_proto::{
    AgentEvent, DoneStatus, HarnessId, Model, ReasoningLevel, RunRequest, SandboxLevel, Session,
    SessionStatus, ToolCall,
};
use serde_json::{Value, json};

fn env_num(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// A turn that streams one text delta per tick and a tool call and result
/// every `segment` ticks (each one closes an assistant segment), then
/// completes after `turn` ticks.
struct LoadHarness {
    tick: Duration,
    segment: u32,
    turn: u32,
}

#[async_trait]
impl Harness for LoadHarness {
    fn id(&self) -> HarnessId {
        HarnessId::Mock
    }
    fn display_name(&self) -> &str {
        "Load"
    }
    fn reasoning_levels(&self) -> &[ReasoningLevel] {
        &[ReasoningLevel::Medium]
    }
    async fn models(&self) -> Result<Vec<Model>, HarnessError> {
        Ok(vec![])
    }
    async fn run(
        &self,
        _request: RunRequest,
        _controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        let (tick, segment, turn) = (self.tick, self.segment, self.turn);
        let stream = futures::stream::unfold((0u32, Vec::<AgentEvent>::new()), move |(mut n, mut queued)| async move {
            if let Some(event) = queued.pop() {
                return Some((Ok(event), (n, queued)));
            }
            if n > turn {
                return None;
            }
            tokio::time::sleep(tick).await;
            n += 1;
            let event = if n > turn {
                AgentEvent::Done { status: DoneStatus::Completed, result: None, error: None, session_id: Some("load".into()) }
            } else if n % segment == 0 {
                queued.push(AgentEvent::ToolResult { id: format!("t{n}"), is_error: false, exit_code: Some(0), output: Some("ok".into()), diff: None });
                AgentEvent::ToolCall { id: format!("t{n}"), call: ToolCall::Exec { command: format!("echo {n}") } }
            } else {
                AgentEvent::TextDelta { text: format!("token {n} of the synthetic reply, ") }
            };
            Some((Ok(event), (n, queued)))
        });
        Ok(stream.boxed())
    }
}

fn run_request(prompt: &str, cwd: &str) -> RunRequest {
    RunRequest {
        origin: Default::default(),
        scheduled_task: None,
        scheduled_notion_writes: None,
        approval_rules: false,
        prompt: prompt.into(),
        harness: None,
        model: None,
        reasoning: None,
        model_options: Default::default(),
        cwd: cwd.into(),
        sandbox: SandboxLevel::WorkspaceWrite,
        auto_approve: true,
        attachments: Vec::new(),
        worktree: None,
        resume: None,
        fork_from: None,
        instructions: None,
    }
}

fn proc_ticks(stat: &str) -> u64 {
    let fields: Vec<_> = stat.rsplit_once(')').map(|(_, rest)| rest).unwrap_or("").split_whitespace().collect();
    fields.get(11).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0)
        + fields.get(12).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0)
}

/// (whole process, client threads) CPU ticks.
fn cpu_ticks() -> (u64, u64) {
    let total = proc_ticks(&std::fs::read_to_string("/proc/self/stat").unwrap());
    let mut clients = 0;
    for task in std::fs::read_dir("/proc/self/task").unwrap().flatten() {
        if let Ok(stat) = std::fs::read_to_string(task.path().join("stat"))
            && stat.contains("(mcp-client")
        {
            clients += proc_ticks(&stat);
        }
    }
    (total, clients)
}

fn clk_tck() -> f64 {
    // SAFETY: sysconf has no preconditions.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if ticks > 0 { ticks as f64 } else { 100.0 }
}

struct Live {
    chat: String,
    space: String,
    cwd: String,
}

struct Seeded {
    live: Vec<Live>,
    /// Chats with no session row, for `wait_for_turn` waiters.
    idle_chats: Vec<String>,
}

/// Load a real registry1 snapshot, with home paths moved under `root`.
fn seed_real(path: &str, root: &std::path::Path, data: &std::path::Path) -> (String, std::path::PathBuf) {
    let text = std::fs::read_to_string(path).expect("registry copy");
    let moved = format!("{}/home/", root.display());
    let text = text.replace("/home/david/", &moved);
    let snapshot: Value = serde_json::from_str(&text).unwrap();
    let device = snapshot["deviceId"].as_str().unwrap().to_owned();
    std::fs::create_dir_all(data).unwrap();
    std::fs::write(data.join("device-id"), &device).unwrap();
    for row in snapshot["rows"].as_array().unwrap() {
        if row["kind"] == "spaces"
            && let Some(path) = row["fields"]["path"].as_str()
            && path.starts_with(&moved)
        {
            let _ = std::fs::create_dir_all(path);
        }
    }
    let store_root = EngineProfile::local_store_root(data);
    std::fs::create_dir_all(&store_root).unwrap();
    let store = mast_sync::DocsStore::open(&store_root).unwrap();
    store.save_snapshot(mast_doc::REGISTRY_DOC_ID, text.as_bytes()).unwrap();
    drop(store);
    (device, store_root)
}

fn pick_real(core: &EngineCore, live: usize, waiters: usize) -> Seeded {
    let chats = core.workspace.read_chats().unwrap();
    let mut open: Vec<_> = chats.iter().filter(|c| !c.archived && c.space_id.is_some()).collect();
    open.sort_by_key(|c| std::cmp::Reverse(c.last_message_at));
    let live: Vec<Live> = open
        .iter()
        .take(live)
        .map(|c| Live { chat: c.id.clone(), space: c.space_id.clone().unwrap(), cwd: c.cwd.clone().unwrap_or_else(|| "/tmp".into()) })
        .collect();
    let idle_chats = open.iter().skip(live.len()).take(waiters).map(|c| c.id.clone()).collect();
    Seeded { live, idle_chats }
}

fn seed_synthetic(core: &EngineCore, root: &std::path::Path, device: &str, chats: usize, live: usize, waiters: usize) -> Seeded {
    let ws = &core.workspace;
    let spaces: Vec<String> = (0..10).map(|i| format!("space-{i}")).collect();
    for (i, space) in spaces.iter().enumerate() {
        let path = root.join(format!("repo-{i}"));
        std::fs::create_dir_all(&path).unwrap();
        ws.create_space(space, device, path.to_str().unwrap(), Some(format!("Space {i}")), false).unwrap();
    }
    let mut out = Seeded { live: Vec::new(), idle_chats: Vec::new() };
    let now = chrono::Utc::now();
    for i in 0..chats {
        let chat = format!("chat-{i:05}");
        let space = &spaces[i % spaces.len()];
        let cwd = root.join(format!("repo-{}", i % spaces.len())).to_string_lossy().into_owned();
        ws.create_chat(&chat, Some(space), Some(device), None, Some(cwd.clone())).unwrap();
        ws.rename_chat(&chat, &format!("Synthetic chat {i} working on a feature")).unwrap();
        ws.note_message(&chat, "A finished assistant message preview of moderate length for the sidebar.");
        let is_live = i < live;
        let is_waiter_target = !is_live && i < live + waiters;
        if !is_waiter_target {
            ws.record_session(&Session {
                last_completed_turn: Some(format!("turn-{i}")),
                awaiting_input: None,
                last_turn_tool_failures: None,
                todo_progress: None,
                job_wait: None,
                chat_id: chat.clone(),
                device_id: device.into(),
                status: SessionStatus::Idle,
                started_at: Some(now - chrono::Duration::hours(2)),
                updated_at: now - chrono::Duration::minutes(i as i64),
            });
        }
        if is_live {
            out.live.push(Live { chat: chat.clone(), space: space.clone(), cwd });
        } else if is_waiter_target {
            out.idle_chats.push(chat.clone());
        } else if i % 8 != 0 {
            ws.set_chat_archived(&chat, true).unwrap();
        }
    }
    out
}

fn user(device: &str) -> mast_proto::WorkOutlineActor {
    mast_proto::WorkOutlineActor {
        kind: mast_proto::WorkOutlineActorKind::User,
        device_id: device.into(),
        chat_id: None,
        message_id: None,
    }
}

/// The hand-off watcher's load on a busy laptop: chats it judges again on
/// every pass. Each coordinator is a role-less chat past the absolute limit
/// with two live workers it started, its last turn complete, held at the
/// quiet point by a running command (the returned guards keep them running).
/// Its Space has a sizeable outline and a directive ledger.
fn seed_handoff_load(
    core: &EngineCore, root: &std::path::Path, device: &str, coordinators: usize, items: usize, directives: usize,
) -> Vec<impl Drop + use<>> {
    use mast_proto::directives::{DirectiveKind, DirectiveScope, ProposeDirectiveParams};
    use mast_proto::{CreateWorkItemParams, UpdateWorkItemParams, WorkItemChanges, WorkOutlineMutation, WorkOutlinePlacement};
    let mut guards = Vec::new();
    if coordinators == 0 && directives == 0 {
        return guards;
    }
    let ws = &core.workspace;
    let space = "handoff-space";
    let path = root.join("handoff-repo");
    std::fs::create_dir_all(&path).unwrap();
    ws.create_space(space, device, path.to_str().unwrap(), Some("Hand-off load".into()), false).unwrap();
    let mutate = |mutation: WorkOutlineMutation| ws.work_outline_mutate(&mutation, &user(device), &[]).unwrap();
    let project = mutate(WorkOutlineMutation::CreateWorkItem(CreateWorkItemParams {
        space_id: space.into(), parent_work_item_id: None, placement: WorkOutlinePlacement::Last,
        title: "Load project".into(), description: None, status: None, operation_id: "load-project".into(),
    }))
    .work_item_id
    .unwrap();
    mutate(WorkOutlineMutation::UpdateWorkItem(UpdateWorkItemParams {
        work_item_id: project.clone(),
        changes: WorkItemChanges { is_project: Some(true), ..Default::default() },
        operation_id: "load-project-mark".into(),
    }));
    for i in 0..items {
        mutate(WorkOutlineMutation::CreateWorkItem(CreateWorkItemParams {
            space_id: space.into(), parent_work_item_id: Some(project.clone()), placement: WorkOutlinePlacement::Last,
            title: format!("Load item {i}"), description: Some(format!("Synthetic work item {i} with a short description.")),
            status: None, operation_id: format!("load-item-{i}"),
        }));
    }
    for i in 0..directives {
        mutate(WorkOutlineMutation::ProposeDirective(Box::new(ProposeDirectiveParams {
            space_id: Some(space.into()),
            scope: DirectiveScope::space_root(),
            kind: DirectiveKind::Rule,
            topic: String::new(),
            text: format!("Load rule {i}: keep slot {} free for the gate unless the Manager says otherwise.", i % 6),
            source: None,
            supersedes: Vec::new(),
            expires_when: None,
            rationale: None,
            operation_id: format!("load-directive-{i}"),
        })));
    }
    let cwd = path.to_string_lossy().into_owned();
    let now = chrono::Utc::now();
    for k in 0..coordinators {
        let chat = format!("load-coord-{k:03}");
        ws.create_chat(&chat, Some(space), Some(device), None, Some(cwd.clone())).unwrap();
        ws.rename_chat(&chat, &format!("Load coordinator {k}")).unwrap();
        for w in 0..2 {
            ws.create_chat_with_parent(&format!("{chat}-w{w}"), Some(space), Some(device), None, Some(cwd.clone()), Some(chat.clone()))
                .unwrap();
        }
        // Past the 250k absolute limit, short of the ceiling.
        core.doc_host.open(&chat).unwrap().doc().update_context_usage(Some(260_000), Some(1_000_000)).unwrap();
        guards.push(mast_engine::agent_tools::track_running_command_for_test(&chat, &format!("load-run-{k}")));
        ws.record_session(&Session {
            last_completed_turn: Some(format!("load-coord-turn-{k}")),
            awaiting_input: None,
            last_turn_tool_failures: None,
            todo_progress: None,
            job_wait: None,
            chat_id: chat,
            device_id: device.into(),
            status: SessionStatus::Idle,
            started_at: Some(now - chrono::Duration::hours(1)),
            updated_at: now,
        });
    }
    guards
}

#[derive(Default)]
struct Latencies(std::sync::Mutex<std::collections::BTreeMap<String, (Vec<u128>, u64)>>);

impl Latencies {
    fn add(&self, tool: &str, ms: u128, failed: bool) {
        let mut map = self.0.lock().unwrap();
        let entry = map.entry(tool.to_owned()).or_default();
        entry.0.push(ms);
        entry.1 += failed as u64;
    }
    fn report(&self, phase: &str) {
        let mut map = self.0.lock().unwrap();
        for (tool, (samples, failed)) in map.iter_mut() {
            samples.sort_unstable();
            let at = |q: f64| samples.get(((samples.len() as f64 - 1.0) * q).round() as usize).copied().unwrap_or(0);
            eprintln!(
                "LOAD latency phase={phase} tool={tool} n={} failed={failed} p50_ms={} p95_ms={} max_ms={}",
                samples.len(),
                at(0.5),
                at(0.95),
                samples.last().copied().unwrap_or(0)
            );
        }
        map.clear();
    }
}

fn print_probe(phase: &str, secs: f64) {
    // The top entries, plus every registry write counter (they carry no
    // time, so they sort last): what changes the registry, and from where.
    let writes = |label: &str| label.starts_with("registry.write ") || label.starts_with("registry.mutate_noop") || label == "registry.changed_bump" || label.starts_with("handoff.");
    for (label, s) in perf_probe::snapshot().into_iter().enumerate().filter(|(i, (label, _))| *i < 45 || writes(label)).map(|(_, entry)| entry) {
        eprintln!(
            "LOAD probe phase={phase} count={} per_s={:.1} busy_ms={} wait_ms={} cpu_ms={} bytes={} | {label}",
            s.count,
            s.count as f64 / secs,
            s.busy_ns / 1_000_000,
            s.wait_ns / 1_000_000,
            s.cpu_ns / 1_000_000,
            s.bytes
        );
    }
    perf_probe::reset();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "engine CPU under many live sessions; desktop measurement"]
async fn session_load_bench() {
    let live_n = env_num("MAST_LOAD_LIVE", 25) as usize;
    let waiters_n = env_num("MAST_LOAD_WAITERS", 8) as usize;
    let callers_n = env_num("MAST_LOAD_CALLERS", 25) as usize;
    let phase_secs = env_num("MAST_LOAD_PHASE_SECS", 40);
    let tick_ms = env_num("MAST_LOAD_TICK_MS", 100);
    let phases: Vec<String> = std::env::var("MAST_LOAD_PHASES")
        .unwrap_or_else(|_| "idle,traffic,waiters,callers,callers_only".into())
        .split(',')
        .map(str::to_owned)
        .collect();

    let tmp = tempfile::Builder::new().prefix("mast-load-").tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let data = root.join("data");
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(LoadHarness {
        tick: Duration::from_millis(tick_ms),
        segment: 15,
        turn: 60,
    }));
    let real = std::env::var("MAST_LOAD_REGISTRY").ok();
    let setup = Instant::now();
    let (device, profile) = match &real {
        Some(path) => {
            let (device, _) = seed_real(path, &root, &data);
            (device, EngineProfile::local(&data).unwrap())
        }
        None => {
            std::fs::create_dir_all(&data).unwrap();
            std::fs::write(data.join("device-id"), "load-device").unwrap();
            ("load-device".to_owned(), EngineProfile::local(&data).unwrap())
        }
    };
    let core = EngineCore::assemble_with_profile(profile, Arc::new(registry), HarnessId::Mock, None).expect("engine assembles");
    // Opt-in: it polls the real `gh`.
    if std::env::var("MAST_LOAD_EXTERNAL_RUNS").as_deref() == Ok("1") {
        core.start_external_runs();
    }
    let seeded = match &real {
        Some(_) => pick_real(&core, live_n, waiters_n),
        None => seed_synthetic(&core, &root, &device, env_num("MAST_LOAD_CHATS", 1373) as usize, live_n, waiters_n),
    };
    let coordinators_n = env_num("MAST_LOAD_COORDINATORS", 0) as usize;
    let directives_n = env_num("MAST_LOAD_DIRECTIVES", 0) as usize;
    let _held_commands = seed_handoff_load(
        &core, &root, &device, coordinators_n, env_num("MAST_LOAD_ITEMS", 400) as usize, directives_n,
    );
    let chats = core.workspace.read_chats().unwrap();
    eprintln!(
        "LOAD setup real={} chats={} archived={} sessions={} live={} waiters={} callers={} coordinators={coordinators_n} directives={directives_n} secs={:.1}",
        real.is_some(),
        chats.len(),
        chats.iter().filter(|c| c.archived).count(),
        core.workspace.read_sessions().unwrap().len(),
        seeded.live.len(),
        seeded.idle_chats.len(),
        callers_n,
        setup.elapsed().as_secs_f64()
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let service: Arc<dyn mast_rpc::RpcService> = Arc::new(perf_probe::ProbedService(core.rpc_service()));
    let server = tokio::spawn(mast_rpc::serve_ws_listener(listener, service));

    let tokens = core.sessions.agent_tokens();
    let leases: Vec<_> = seeded
        .live
        .iter()
        .enumerate()
        .map(|(i, l)| tokens.mint(&l.chat, &format!("load-run-{i}"), &l.space, &device))
        .collect();
    let client_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .thread_name("mcp-client")
        .enable_all()
        .build()
        .unwrap();

    // Frame sizes the MCP path pulls on every chat lookup.
    {
        let mast = mast_mcp::Mast::new(url.clone(), Some(leases[0].token().to_owned()));
        let chats_bytes = serde_json::to_vec(&mast.snapshot(mast_rpc::methods::WATCH_CHATS, json!({})).await.unwrap()).unwrap().len();
        let sessions_bytes = serde_json::to_vec(&mast.snapshot(mast_rpc::methods::WATCH_SESSIONS, json!({})).await.unwrap()).unwrap().len();
        eprintln!("LOAD frames watch_chats_bytes={chats_bytes} watch_sessions_bytes={sessions_bytes}");
    }

    perf_probe::set_enabled(true);
    eprintln!("LOAD settle 20s");
    tokio::time::sleep(Duration::from_secs(20)).await;
    perf_probe::reset();

    let traffic_on = Arc::new(AtomicBool::new(false));
    let callers_on = Arc::new(AtomicBool::new(false));
    let latencies = Arc::new(Latencies::default());
    let mut drivers = Vec::new();
    for (i, l) in seeded.live.iter().enumerate() {
        let sessions = core.sessions.clone();
        let (chat, cwd, on) = (l.chat.clone(), l.cwd.clone(), traffic_on.clone());
        drivers.push(tokio::spawn(async move {
            // Stagger the chats over one turn's length.
            tokio::time::sleep(Duration::from_millis(i as u64 * 250)).await;
            let mut turn = 0;
            loop {
                if !on.load(Ordering::Relaxed) {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
                turn += 1;
                if let Err(error) = sessions.dispatch(&chat, HarnessId::Mock, run_request(&format!("load turn {turn}"), &cwd), None).await {
                    eprintln!("LOAD dispatch failed chat={chat}: {error}");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
                while sessions.session_status(&chat).is_some_and(|s| s.status == SessionStatus::Working) {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }));
    }

    let mut waiters = Vec::new();
    let mut callers = Vec::new();
    let token_of = |i: usize| leases[i % leases.len()].token().to_owned();
    let mut last = cpu_ticks();
    let tck = clk_tck();
    for phase in &phases {
        match phase.as_str() {
            "idle" => {}
            "traffic" => traffic_on.store(true, Ordering::Relaxed),
            "waiters" => {
                traffic_on.store(true, Ordering::Relaxed);
                // GUI-like subscribers: hold WatchChats and WatchSessions
                // open and drain every frame.
                for i in 0..env_num("MAST_LOAD_WATCHERS", 2) as usize {
                    for method in [mast_rpc::methods::WATCH_CHATS, mast_rpc::methods::WATCH_SESSIONS] {
                        let mast = Arc::new(mast_mcp::Mast::new(url.clone(), Some(token_of(i))));
                        waiters.push(client_rt.spawn(async move {
                            let Ok(mut rx) = mast.subscribe(method, json!({})).await else { return };
                            while rx.recv().await.is_some() {}
                        }));
                    }
                }
                for (i, chat_id) in seeded.idle_chats.iter().enumerate() {
                    let mast = Arc::new(mast_mcp::Mast::new(url.clone(), Some(token_of(i))));
                    let chat = core.workspace.chat(chat_id).unwrap().unwrap();
                    waiters.push(client_rt.spawn(async move {
                        let _ = mast.wait_for_turn(&chat, None, true, Duration::from_secs(3600)).await;
                    }));
                }
            }
            "callers" | "callers_only" => {
                traffic_on.store(phase == "callers", Ordering::Relaxed);
                if callers.is_empty() {
                    for i in 0..callers_n {
                        let mast = Arc::new(mast_mcp::Mast::new(url.clone(), Some(token_of(i))));
                        let tools = mast_mcp::Tools::new(mast);
                        let own = seeded.live[i % seeded.live.len()].chat.clone();
                        let (on, lat) = (callers_on.clone(), latencies.clone());
                        callers.push(client_rt.spawn(async move {
                            tokio::time::sleep(Duration::from_millis(i as u64 * 40)).await;
                            let calls = [
                                ("whoami", json!({})),
                                ("read_chat", json!({ "chat": own, "limit": 10 })),
                                ("work_outline_read_current", json!({})),
                            ];
                            let mut id = 0;
                            loop {
                                if !on.load(Ordering::Relaxed) {
                                    tokio::time::sleep(Duration::from_millis(200)).await;
                                    continue;
                                }
                                for (tool, args) in &calls {
                                    id += 1;
                                    let started = Instant::now();
                                    let reply = tokio::time::timeout(
                                        Duration::from_secs(30),
                                        mast_mcp::benchmark_handle_request(&tools, json!(id), "tools/call", json!({ "name": tool, "arguments": args })),
                                    )
                                    .await;
                                    let failed = match &reply {
                                        Ok(reply) => reply.get("error").is_some() || reply["result"]["isError"] == json!(true),
                                        Err(_) => true,
                                    };
                                    if failed && id <= 3 {
                                        eprintln!("LOAD call failed tool={tool}: {reply:?}");
                                    }
                                    lat.add(tool, started.elapsed().as_millis(), failed);
                                }
                                tokio::time::sleep(Duration::from_secs(1)).await;
                            }
                        }));
                    }
                }
                callers_on.store(true, Ordering::Relaxed);
            }
            other => panic!("unknown phase {other}"),
        }
        perf_probe::reset();
        last = cpu_ticks();
        let started = Instant::now();
        tokio::time::sleep(Duration::from_secs(phase_secs)).await;
        let now = cpu_ticks();
        let secs = started.elapsed().as_secs_f64();
        let total = (now.0 - last.0) as f64 / tck / secs * 100.0;
        let clients = (now.1 - last.1) as f64 / tck / secs * 100.0;
        eprintln!(
            "LOAD cpu phase={phase} secs={secs:.1} engine_pct={:.1} client_pct={clients:.1} total_pct={total:.1}",
            total - clients
        );
        latencies.report(phase);
        print_probe(phase, secs);
    }
    let _ = last;
    traffic_on.store(false, Ordering::Relaxed);
    callers_on.store(false, Ordering::Relaxed);
    for task in drivers {
        task.abort();
    }
    for task in waiters.into_iter().chain(callers) {
        task.abort();
    }
    client_rt.shutdown_background();
    server.abort();
    drop(leases);
    core.shutdown().await;
}
