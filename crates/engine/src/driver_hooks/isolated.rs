//! A runtime for a single sandboxed store opener. The outer lock outlives the
//! runtime, even when an error drops a partially assembled engine.

use std::future::Future;
use std::path::Path;

use tokio::runtime::{Builder, Handle, Runtime};

use crate::{EngineCore, EngineError, EngineRuntime, InstanceLock};

use super::pins_restart_hooks;

pub struct DriverRuntime {
    runtime: Option<Runtime>,
    lock: InstanceLock,
}

impl DriverRuntime {
    pub fn acquire(data: &Path) -> Result<Self, EngineError> {
        // Soak assembly leaves the scheduler and build-queue pass disabled.
        if !mast_harness::soak::enabled() {
            return Err(EngineError::Other(
                "isolated driver runtime requires soak mode".into(),
            ));
        }
        let lock = InstanceLock::acquire(data)?;
        let runtime = Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        Ok(Self {
            runtime: Some(runtime),
            lock,
        })
    }

    pub fn engine_lock(&self) -> Result<InstanceLock, EngineError> {
        // Duplicate the open file description, so dropping either handle
        // cannot release the flock while the other still owns it.
        Ok(self.lock.try_clone()?)
    }

    pub fn block_on<F: Future>(&self, work: F) -> F::Output {
        self.runtime
            .as_ref()
            .expect("driver runtime is live")
            .block_on(work)
    }

    pub fn drain_session(&self, engine: &EngineRuntime) {
        let core = engine.core();
        if let Some(hooks) = pins_restart_hooks(&core.workspace.store_root()) {
            (hooks.teardown_started)();
        }
        self.block_on(async { engine.disconnect_edge() });
        self.drain(core);
    }

    /// Stop producers and join the debounce writer on its original executor.
    pub fn drain(&self, core: &EngineCore) {
        self.block_on(async {
            core.drain_workers().await;
            core.workspace.stop_snapshot_writer().await;
            core.workspace.stamp_device_last_seen();
            core.sessions.clear_doc_host();
        });
    }

    /// Join the generation's runtime and its dedicated ledger writer while
    /// the original store lock is held.
    pub fn quiesce_store(&mut self, core: &EngineCore) {
        self.quiesce();
        // The runtime's producers are gone. Drain already accepted ledger
        // jobs even if the store and sessions retain clones of the writer.
        if let Some(usage) = core.sessions.token_usage() {
            let hooks = pins_restart_hooks(&core.workspace.store_root());
            if let Some(job) = hooks.as_ref().and_then(|hooks| hooks.ledger_job.clone()) {
                // A held test job must not block a Tokio retention flush.
                usage.queue_driver_job(move || job());
            }
            let joining = hooks
                .as_ref()
                .and_then(|hooks| hooks.ledger_joining.as_deref());
            usage.join_driver_writer(|| {
                if let Some(joining) = joining {
                    joining();
                }
            });
        }
    }

    /// Drop the executor without a timeout. This also joins any blocking work
    /// that outlived its async caller, while the same store lock is still held.
    fn quiesce(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            if Handle::try_current().is_ok() {
                // DriverRuntime is owned by the caller, never by a task running
                // on the isolated runtime. Its fallback drop can run on GPUI's
                // Tokio executor, where Tokio forbids dropping another runtime.
                std::thread::spawn(move || drop(runtime))
                    .join()
                    .expect("join driver runtime");
            } else {
                drop(runtime);
            }
        }
    }

    pub fn on_ingress_waiting(core: &EngineCore) {
        if let Some(hooks) = pins_restart_hooks(&core.workspace.store_root()) {
            (hooks.ingress_waiting)();
        }
    }

    pub fn persist_session(&self, core: &EngineCore) -> Result<(), EngineError> {
        if let Some(hooks) = pins_restart_hooks(&core.workspace.store_root()) {
            (hooks.before_final_save)();
        }
        self.persist(core)
    }

    pub fn persist(&self, core: &EngineCore) -> Result<(), EngineError> {
        assert!(
            self.runtime.is_none(),
            "quiesce the driver runtime before saving"
        );
        core.doc_host.flush_all();
        core.workspace.persist_driver_snapshot()
    }
}

impl Drop for DriverRuntime {
    fn drop(&mut self) {
        self.quiesce();
    }
}
