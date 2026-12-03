//! The spec loop driver: runs a project's [`SpecOrchestrator`] in the
//! background, and only when a Manager (or an admin chat) asks.
//!
//! Decision D-2: nothing here starts by itself. The engine never calls
//! [`SpecLoopDriver::start`] at boot, on a plan pin or on project creation;
//! after a restart a project's saved row just sits at its stage until the
//! Manager calls `spec_loop` start again, which resumes it.
//!
//! One task per project, never two. [`SpecLoopDriver::stop`] is cooperative:
//! the running stage finishes (every world effect is safe to repeat), then
//! the driver saves `halted` and exits.
//!
//! A started run waits by itself only on [`Step::Pending`] (the spec auditors
//! are running): it asks again every [`SpecLoopDriver::with_pending_poll`]
//! interval until they report. That stays inside the run the Manager started,
//! so D-2 holds; a stop wakes the wait at once.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use mast_proto::OrchestrationState;
use tokio::task::JoinHandle;

use crate::spec_orchestrator::{SpecOrchestrator, StateStore, Step};

/// Tells the project's Manager where the loop stopped. One short line per
/// stop; the Manager decides what to do about it.
pub trait LoopNotifier: Send + Sync {
    fn notify(&self, project_id: &str, line: &str);
}

/// Drops every line (a driver with nobody to tell, and tests).
pub struct NoNotifier;

impl LoopNotifier for NoNotifier {
    fn notify(&self, _project_id: &str, _line: &str) {}
}

struct Running {
    stop: Arc<AtomicBool>,
    /// A `start` found this task running: if it is about to end on a block,
    /// it retries the stage once instead, so that start is never lost.
    again: Arc<AtomicBool>,
    /// Wakes a pending-audit wait (a stop).
    wake: Arc<tokio::sync::Notify>,
    task: JoinHandle<()>,
}

/// How often a running loop asks a pending audit again, by default.
pub const PENDING_POLL: Duration = Duration::from_secs(60);

/// Why a driver call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopError {
    /// The caller must change the call (the first start names no spec).
    Invalid(String),
    /// The engine failed: the saved row could not be read or written, or
    /// there is no runtime to drive the loop on. A retry may succeed.
    Internal(String),
}

impl std::fmt::Display for LoopError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) | Self::Internal(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for LoopError {}

/// Store and runtime failures are the engine's, not the caller's.
impl From<String> for LoopError {
    fn from(message: String) -> Self {
        Self::Internal(message)
    }
}

/// What `start` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Started {
    /// A task now drives the project.
    Started(OrchestrationState),
    /// One already was; nothing changed.
    AlreadyRunning(OrchestrationState),
    /// One was running with a stop pending; the stop is cancelled and it carries on.
    Resumed(OrchestrationState),
}

/// A project's loop as `status` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopStatus {
    /// A driver task is running right now.
    pub running: bool,
    /// The saved row; `None` when the loop was never started.
    pub state: Option<OrchestrationState>,
}

/// Builds the orchestrator (and its world) for one `(space, project)`.
pub type OrchestratorFactory = Arc<dyn Fn(&str, &str) -> Arc<SpecOrchestrator> + Send + Sync>;

pub struct SpecLoopDriver {
    factory: OrchestratorFactory,
    store: Arc<dyn StateStore>,
    notifier: Arc<dyn LoopNotifier>,
    running: Arc<Mutex<HashMap<String, Running>>>,
    pending_poll: Duration,
}

/// The per-task signals `drive` reads.
struct Signals {
    stop: Arc<AtomicBool>,
    again: Arc<AtomicBool>,
    wake: Arc<tokio::sync::Notify>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl SpecLoopDriver {
    pub fn new(factory: OrchestratorFactory, store: Arc<dyn StateStore>, notifier: Arc<dyn LoopNotifier>) -> Self {
        Self { factory, store, notifier, running: Arc::new(Mutex::new(HashMap::new())), pending_poll: PENDING_POLL }
    }

    /// How long a running loop waits before asking a pending audit again.
    pub fn with_pending_poll(mut self, poll: Duration) -> Self {
        self.pending_poll = poll;
        self
    }

    /// Whether a task drives `project_id` now. A finished task is forgotten.
    pub fn is_running(&self, project_id: &str) -> bool {
        let mut running = lock(&self.running);
        if running.get(project_id).is_some_and(|r| r.task.is_finished()) {
            running.remove(project_id);
        }
        running.contains_key(project_id)
    }

    /// Start (or resume) the project's loop. `spec_artifact_id` is required
    /// the first time; a resume ignores it and keeps the pinned spec.
    pub fn start(&self, space_id: &str, project_id: &str, spec_artifact_id: Option<&str>) -> Result<Started, LoopError> {
        let mut running = lock(&self.running);
        if running.get(project_id).is_some_and(|r| r.task.is_finished()) {
            running.remove(project_id);
        }
        if let Some(entry) = running.get(project_id) {
            let state = self.store.load(project_id)?.unwrap_or_default();
            // `swap` under the lock: the task commits a stop under this same
            // lock, so either it has not yet and this cancels it, or it has and
            // the entry is already gone.
            // Also under the lock: a task about to end on a block retries
            // its stage for this start instead of ending.
            entry.again.store(true, Ordering::SeqCst);
            if entry.stop.swap(false, Ordering::SeqCst) {
                return Ok(Started::Resumed(state));
            }
            return Ok(Started::AlreadyRunning(state));
        }
        let handle = tokio::runtime::Handle::try_current().map_err(|_| "no async runtime to run the spec loop on".to_owned())?;
        let orchestrator = (self.factory)(space_id, project_id);
        let mut state = match self.store.load(project_id)? {
            Some(saved) => saved,
            None => {
                let spec = spec_artifact_id
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| LoopError::Invalid("name the specArtifactId to start the loop".into()))?;
                orchestrator.begin(space_id, project_id, spec)?
            }
        };
        if state.halted {
            state.halted = false;
            self.store.save(&state)?;
        }
        let signals = Signals {
            stop: Arc::new(AtomicBool::new(false)),
            again: Arc::new(AtomicBool::new(false)),
            wake: Arc::new(tokio::sync::Notify::new()),
        };
        let (stop, again, wake) = (signals.stop.clone(), signals.again.clone(), signals.wake.clone());
        let task = handle.spawn(Self::drive(
            orchestrator,
            self.store.clone(),
            self.notifier.clone(),
            project_id.to_owned(),
            signals,
            self.running.clone(),
            self.pending_poll,
        ));
        running.insert(project_id.to_owned(), Running { stop, again, wake, task });
        Ok(Started::Started(state))
    }

    /// Ask the loop to stop after its current stage. With no task running the
    /// row is marked halted at once, so a later `start` is the only way on.
    pub fn stop(&self, project_id: &str) -> Result<LoopStatus, LoopError> {
        // One lock across the check and the save, so a `start` cannot slip in
        // between and have its fresh task marked halted behind its back.
        let mut running = lock(&self.running);
        if running.get(project_id).is_some_and(|r| r.task.is_finished()) {
            running.remove(project_id);
        }
        if let Some(entry) = running.get(project_id) {
            entry.stop.store(true, Ordering::SeqCst);
            entry.wake.notify_one();
            return Ok(LoopStatus { running: true, state: self.store.load(project_id)? });
        }
        let state = match self.store.load(project_id)? {
            Some(mut state) => {
                if !state.halted {
                    state.halted = true;
                    self.store.save(&state)?;
                }
                Some(state)
            }
            None => None,
        };
        Ok(LoopStatus { running: false, state })
    }

    pub fn status(&self, project_id: &str) -> Result<LoopStatus, LoopError> {
        Ok(LoopStatus { running: self.is_running(project_id), state: self.store.load(project_id)? })
    }

    /// Run exactly one stage, for a Manager walking the loop by hand. Refused
    /// while a task drives the project.
    pub async fn step_once(&self, space_id: &str, project_id: &str) -> Result<Step, String> {
        if self.is_running(project_id) {
            return Err("the loop is running; stop it first".into());
        }
        (self.factory)(space_id, project_id).step(project_id).await
    }

    async fn drive(
        orchestrator: Arc<SpecOrchestrator>,
        store: Arc<dyn StateStore>,
        notifier: Arc<dyn LoopNotifier>,
        project_id: String,
        signals: Signals,
        registry: Arc<Mutex<HashMap<String, Running>>>,
        pending_poll: Duration,
    ) {
        let Signals { stop, again, wake } = signals;
        let stage = |store: &Arc<dyn StateStore>| store.load(&project_id).ok().flatten().map(|s| s.stage.code()).unwrap_or("?");
        let line = loop {
            if !stop.load(Ordering::SeqCst) {
                // A start that came before this step is answered by it.
                again.store(false, Ordering::SeqCst);
                let (ended, finished) = match orchestrator.step(&project_id).await {
                    Ok(Step::Advanced(_)) => continue,
                    Ok(Step::Pending(reason)) => {
                        // The auditors finish by themselves: ask again after a
                        // pause, or at once when a stop wakes the wait.
                        tracing::debug!(project_id, "{reason}; asking again in {pending_poll:?}");
                        tokio::select! {
                            () = tokio::time::sleep(pending_poll) => {}
                            () = wake.notified() => {}
                        }
                        continue;
                    }
                    Ok(Step::Blocked(reason)) => (format!("spec loop blocked at {}: {reason}", stage(&store)), false),
                    Ok(Step::Finished) => ("spec loop finished: closeout is complete".to_owned(), true),
                    Err(error) => (format!("spec loop failed at {}: {error}", stage(&store)), false),
                };
                // End under the registry lock, as a stop does: a start either
                // came first (and this retries the stage for it) or finds the
                // entry gone and begins a new task. Never "already running"
                // for a task that then ends.
                let mut registry = lock(&registry);
                let stopping = stop.load(Ordering::SeqCst);
                if again.swap(false, Ordering::SeqCst) && !stopping && !finished {
                    continue;
                }
                Self::forget(&mut registry, &project_id, &stop);
                if !stopping || finished {
                    break ended;
                }
                // A stop asked while the stage ended: save it, or the row
                // would read neither running nor halted.
                break Self::halt(&store, &project_id);
            }
            // Commit the stop under the registry lock; a `start` that got
            // there first has cleared the flag, so carry on.
            let mut registry = lock(&registry);
            if !stop.load(Ordering::SeqCst) {
                continue;
            }
            Self::forget(&mut registry, &project_id, &stop);
            break Self::halt(&store, &project_id);
        };
        notifier.notify(&project_id, &line);
    }

    /// Save `halted` (called under the registry lock) and say so.
    fn halt(store: &Arc<dyn StateStore>, project_id: &str) -> String {
        let saved = store.load(project_id).and_then(|state| match state {
            Some(mut state) => {
                state.halted = true;
                store.save(&state)
            }
            None => Ok(()),
        });
        match saved {
            Ok(()) => "spec loop stopped; call spec_loop start to resume".to_owned(),
            Err(error) => format!("spec loop stopped but the halt was not saved: {error}"),
        }
    }

    /// Drop this task's registry entry (and only this task's).
    fn forget(registry: &mut HashMap<String, Running>, project_id: &str, stop: &Arc<AtomicBool>) {
        if registry.get(project_id).is_some_and(|entry| Arc::ptr_eq(&entry.stop, stop)) {
            registry.remove(project_id);
        }
    }
}

/// No model-driven patching here: documents are settled by the Manager and the
/// land hook, and the gate then reads the ledger. A row still owed or drifted
/// blocks the audit and closeout (T5), so skipping the model never lets one through.
struct LedgerOnlyResync;

#[async_trait::async_trait]
impl crate::spec_orchestrator::DocResync for LedgerOnlyResync {
    async fn check(&self, _: &[crate::project_resync::DocTarget]) -> Result<crate::project_resync::DocCheck, String> {
        Ok(crate::project_resync::DocCheck::Unchanged)
    }

    fn apply(&self, _: &[crate::project_resync::DocPatch]) -> Result<Vec<crate::project_resync::PatchReport>, String> {
        Ok(Vec::new())
    }
}

/// Logs each stop line. The Manager reads the saved row with `spec_loop` status.
pub struct LogNotifier;

impl LoopNotifier for LogNotifier {
    fn notify(&self, project_id: &str, line: &str) {
        tracing::info!(project_id, "{line}");
    }
}

/// The engine's driver: real world, the workspace as the state store. `None`
/// when the engine has no living-docs ledger (the doc gate cannot be read).
/// Nothing is started here; see the module comment.
pub fn engine_driver(
    workspace: &crate::workspace_host::WorkspaceHost,
    artifacts: &crate::artifacts::ArtifactsService,
    ledger: Option<Arc<crate::living_docs::LivingDocStore>>,
    audit: Arc<dyn crate::spec_world::SpecAuditPort>,
    merge_queue: Option<crate::merge_queue::MergeQueue>,
    activity: Arc<dyn crate::spec_project::ChatActivity>,
) -> Option<Arc<SpecLoopDriver>> {
    let ledger = ledger?;
    let store: Arc<dyn StateStore> = Arc::new(workspace.clone());
    let work_outline = Arc::new(crate::work_outline::WorkOutlineService::new(workspace.clone()));
    let (artifacts, store_for_factory, workspace) = (artifacts.clone(), store.clone(), workspace.clone());
    let factory: OrchestratorFactory = Arc::new(move |space_id: &str, project_id: &str| {
        let world = crate::spec_world::RealSpecWorld {
            project_id: project_id.to_owned(),
            source: Arc::new(crate::spec_world::EngineSpecSource { artifacts: artifacts.clone(), space_id: space_id.to_owned() }),
            audit: audit.clone(),
            project: Arc::new(crate::spec_world::OutlineProject {
                workspace: workspace.clone(),
                work_outline: work_outline.clone(),
                space_id: space_id.to_owned(),
                merge_queue: merge_queue.clone(),
                activity: activity.clone(),
            }),
            ledger: ledger.clone(),
        };
        Arc::new(SpecOrchestrator::new(store_for_factory.clone(), Arc::new(world), Arc::new(LedgerOnlyResync)))
    });
    Some(Arc::new(SpecLoopDriver::new(factory, store, Arc::new(LogNotifier))))
}
