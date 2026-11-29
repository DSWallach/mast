//! Private transport and restart lifecycle for the scheduled-pins driver. The
//! regular desktop and remote backends never transfer ownership through here.

use std::future::{Future, poll_fn};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use mast_engine::{EngineProfile, driver_hooks::DriverRuntime};
use tokio::sync::RwLock;

use super::*;

#[derive(Default)]
struct Admission {
    closed: AtomicBool,
    active: Arc<RwLock<()>>,
}

struct DriverRpc {
    admission: Arc<Admission>,
    service: Arc<dyn RpcService>,
}

#[async_trait]
impl RpcService for DriverRpc {
    async fn handle(&self, method: &str, params: serde_json::Value) -> Result<RpcReply, RpcError> {
        if self.admission.closed.load(Ordering::Acquire) {
            return Err(RpcError::Closed);
        }
        let entered = self.admission.active.clone().read_owned().await;
        if self.admission.closed.load(Ordering::Acquire) {
            return Err(RpcError::Closed);
        }
        let method = method.to_owned();
        let service = self.service.clone();
        // Cancelling a reply task must not release an admitted operation.
        tokio::spawn(async move {
            let _entered = entered;
            service.handle(&method, params).await
        })
        .await
        .map_err(|error| RpcError::Failed(error.to_string()))?
    }
}

enum Life {
    Running {
        executor: DriverRuntime,
        engine: EngineRuntime,
    },
    Quiesced {
        executor: DriverRuntime,
        engine: EngineRuntime,
    },
    Stopped,
}

pub(super) struct DriverEngine {
    life: Mutex<Life>,
    admission: Arc<Admission>,
    client: RpcClient,
}

impl DriverEngine {
    fn open(config: EngineBootConfig) -> anyhow::Result<EngineHandle> {
        anyhow::ensure!(
            config.ipc_port == 0 && config.edge_token.is_none(),
            "isolated driver requires a private offline engine"
        );
        let config = EngineConfig {
            data_dir: config.data_dir,
            edge_url: config.edge_url,
            edge_token: config.edge_token,
            ipc_port: config.ipc_port,
            default_harness: config.default_harness,
            org_id: config.org_id,
            workos_client_id: config.workos_client_id,
        };
        let executor = DriverRuntime::acquire(&config.data_dir)?;
        let (engine, engine_info, admission, client) = executor.block_on(async {
            let auth = Engine::build_auth(&config).await;
            let profile = EngineProfile::local(&config.data_dir)?;
            let engine_info = Engine::engine_info(&config, WorkspaceScope::Local)?;
            let engine =
                Engine::assemble_runtime_with_lock(&config, auth, profile, executor.engine_lock()?)
                    .await?;
            let admission = Arc::new(Admission::default());
            let client = memory_client(Arc::new(DriverRpc {
                admission: admission.clone(),
                service: engine.core().rpc_service(),
            }));
            Ok::<_, anyhow::Error>((engine, engine_info, admission, client))
        })?;
        let driver = Arc::new(Self {
            life: Mutex::new(Life::Running { executor, engine }),
            admission,
            client,
        });
        Ok(EngineHandle {
            inner: driver.clone(),
            engine_info,
            deferred_state: None,
            driver: Some(driver),
        })
    }

    fn close(&self) -> anyhow::Result<()> {
        let mut life = self
            .life
            .lock()
            .map_err(|_| anyhow::anyhow!("driver teardown panicked"))?;
        if let Life::Running { executor, engine } = &mut *life {
            // Refuse new calls immediately, then wait for the admitted work.
            self.admission.closed.store(true, Ordering::Release);
            executor.block_on(async {
                let mut fence = std::pin::pin!(self.admission.active.write());
                let mut reported = false;
                let _drained = poll_fn(|cx| {
                    let state = fence.as_mut().poll(cx);
                    if state.is_pending() && !reported {
                        reported = true;
                        DriverRuntime::on_ingress_waiting(engine.core());
                    }
                    state
                })
                .await;
            });
            executor.drain_session(engine);
            executor.quiesce();
            let Life::Running { executor, engine } = std::mem::replace(&mut *life, Life::Stopped)
            else {
                unreachable!("serialized driver teardown changed phase");
            };
            *life = Life::Quiesced { executor, engine };
        }
        if let Life::Quiesced { executor, engine } = &*life {
            // A failed save retains this phase and the original instance lock.
            executor.persist_session(engine.core())?;
            *life = Life::Stopped;
        }
        Ok(())
    }

    pub(super) async fn shutdown_checked(self: &Arc<Self>) -> anyhow::Result<()> {
        let owner = self.clone();
        // Once dispatched, blocking work owns the joins and store even when
        // its waiter is cancelled. A second call serializes on the same phase.
        tokio::task::spawn_blocking(move || owner.close()).await?
    }
}

#[async_trait]
impl EngineBackend for DriverEngine {
    fn client(&self) -> &RpcClient {
        &self.client
    }

    fn mode(&self) -> EngineMode {
        EngineMode::InProcess
    }

    async fn shutdown(&self) {
        // The fixture has no desktop quit command. Its close is initiated by
        // the driver so pin acknowledgements can be observed first.
    }
}

impl EngineHandle {
    pub(in crate::state) async fn bootstrap_driver(
        config: EngineBootConfig,
    ) -> anyhow::Result<Self> {
        tokio::task::spawn_blocking(move || DriverEngine::open(config)).await?
    }
}
