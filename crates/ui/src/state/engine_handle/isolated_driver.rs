//! Private transport and restart lifecycle for the scheduled-pins driver. The
//! regular desktop and remote backends never transfer ownership through here.

use std::collections::HashSet;
use std::future::{Future, poll_fn};
use std::sync::Mutex;

use futures::StreamExt;
use mast_engine::{EngineProfile, driver_hooks::DriverRuntime};
use mast_proto::{SidebarPinChange, SidebarSectionChange};
use tokio::sync::{RwLock, mpsc, watch};

use super::*;

#[derive(Default)]
struct Admission {
    closed: watch::Sender<bool>,
    active: Arc<RwLock<()>>,
}

struct DriverRpc {
    admission: Arc<Admission>,
    service: Arc<dyn RpcService>,
    existing_runs: HashSet<String>,
}

impl DriverRpc {
    fn fixture_method(&self, method: &str, params: &serde_json::Value) -> bool {
        let existing_run = || {
            params
                .get("chatId")
                .and_then(|value| value.as_str())
                .is_some_and(|id| self.existing_runs.contains(id))
        };
        match method {
            // Attachment, outline, and the existing run's transcript and queue.
            methods::AUTH_STATUS
            | methods::LOCAL_DEVICE
            | methods::WATCH_CHATS
            | methods::WATCH_SESSIONS
            | methods::WATCH_SIDEBAR_PREFERENCES
            | methods::WATCH_DEVICES
            | methods::WATCH_CONNECTIVITY
            | methods::WATCH_TRANSFERS
            | methods::WATCH_CHAT_DIFF_TARGETS
            | methods::WATCH_SPACES
            | methods::WATCH_WORK_OUTLINE => true,
            methods::WATCH_DOC_MESSAGES | methods::WATCH_QUEUE => existing_run(),
            methods::SCHEDULED_TASKS => {
                params.get("action").and_then(|v| v.as_str()) == Some("list")
            }
            methods::MUTATE => match params.get("op").and_then(|v| v.as_str()) {
                Some("markChatSeen") => existing_run(),
                Some("changeSidebarPin") => matches!(
                    params.get("change").cloned().map(serde_json::from_value),
                    Some(Ok(SidebarPinChange::Section {
                        change: SidebarSectionChange::PinScheduled { .. },
                    }))
                ),
                _ => false,
            },
            _ => false,
        }
    }
}

#[async_trait]
impl RpcService for DriverRpc {
    async fn handle(&self, method: &str, params: serde_json::Value) -> Result<RpcReply, RpcError> {
        let mut closed = self.admission.closed.subscribe();
        if *closed.borrow() {
            return Err(RpcError::Closed);
        }
        if !self.fixture_method(method, &params) {
            return Err(RpcError::Failed(format!(
                "{method} is outside the scheduled-pins fixture RPC boundary"
            )));
        }
        let entered = self.admission.active.clone().read_owned().await;
        if *closed.borrow_and_update() {
            return Err(RpcError::Closed);
        }
        let method = method.to_owned();
        let service = self.service.clone();
        // Cancelling a reply task must not release an admitted operation.
        tokio::spawn(async move {
            let reply = service.handle(&method, params).await?;
            let RpcReply::Stream(mut stream) = reply else {
                return Ok(reply);
            };
            let (send, receive) = mpsc::channel(1);
            // Own the engine subscription separately from the wire stream, so
            // closing can drop and join it even if the client stops reading.
            tokio::spawn(async move {
                let _entered = entered;
                tokio::select! {
                    biased;
                    _ = closed.changed() => {}
                    _ = send.closed() => {}
                    _ = async {
                        while let Some(item) = stream.next().await {
                            if send.send(item).await.is_err() {
                                break;
                            }
                        }
                    } => {}
                }
                drop(stream);
            });
            Ok(RpcReply::Stream(
                futures::stream::unfold(receive, |mut receive| async move {
                    let item = receive.recv().await?;
                    Some((item, receive))
                })
                .boxed(),
            ))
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
            let core = engine.core();
            let existing_runs = core
                .workspace
                .read_chats()?
                .into_iter()
                .filter(|chat| {
                    chat.device_id == core.device_id && chat.scheduled_task_info.is_some()
                })
                .map(|chat| chat.id)
                .collect();
            let admission = Arc::new(Admission::default());
            let client = memory_client(Arc::new(DriverRpc {
                admission: admission.clone(),
                service: core.rpc_service(),
                existing_runs,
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

    fn close(&self, progress: impl Fn(&'static str)) -> anyhow::Result<()> {
        progress("acquiring the checked shutdown owner");
        let mut life = self
            .life
            .lock()
            .map_err(|_| anyhow::anyhow!("driver teardown panicked"))?;
        if let Life::Running { executor, engine } = &mut *life {
            // Refuse new calls immediately, then wait for the admitted work.
            progress("closing and draining fixture RPC ingress");
            self.admission.closed.send_replace(true);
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
            progress("draining engine workers and joining the registry writer");
            executor.drain_session(engine);
            progress("joining the isolated runtime and ledger writer");
            executor.quiesce_store(engine.core());
            progress("closing pending client RPC calls and streams");
            self.client.finish_transport_shutdown();
            let Life::Running { executor, engine } = std::mem::replace(&mut *life, Life::Stopped)
            else {
                unreachable!("serialized driver teardown changed phase");
            };
            *life = Life::Quiesced { executor, engine };
        }
        if let Life::Quiesced { executor, engine } = &*life {
            // A failed save retains this phase and the original instance lock.
            progress("entering checked persistence");
            let persisted = executor.persist_session(engine.core());
            progress(if persisted.is_ok() {
                "checked persistence succeeded"
            } else {
                "checked persistence returned an error"
            });
            persisted?;
            *life = Life::Stopped;
        }
        Ok(())
    }

    pub(super) async fn shutdown_checked(
        self: &Arc<Self>,
        progress: impl Fn(&'static str) + Send + 'static,
    ) -> anyhow::Result<()> {
        let owner = self.clone();
        // Once dispatched, blocking work owns the joins and store even when
        // its waiter is cancelled. A second call serializes on the same phase.
        tokio::task::spawn_blocking(move || owner.close(progress)).await?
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
