use super::*;
use std::sync::{
    RwLock,
    atomic::{AtomicU64, Ordering},
    mpsc,
};

type Job = Box<dyn FnOnce(&TokenUsage) + Send>;

pub(super) struct Writer {
    worker: RwLock<Option<Worker>>,
    dropped: AtomicU64,
}

struct Worker {
    sender: mpsc::SyncSender<Job>,
    thread: std::thread::JoinHandle<()>,
}

impl Writer {
    pub(super) fn start(usage: TokenUsage) -> Result<Self, EngineError> {
        let (sender, receiver) = mpsc::sync_channel::<Job>(256);
        let thread = std::thread::Builder::new()
            .name("token-usage".into())
            .spawn(move || {
                for job in receiver {
                    job(&usage);
                }
            })
            .map_err(fail)?;
        Ok(Self {
            worker: RwLock::new(Some(Worker { sender, thread })),
            dropped: AtomicU64::new(0),
        })
    }

    pub(super) fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    fn close(&self, before_join: impl FnOnce()) {
        let mut worker = self
            .worker
            .write()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(Worker { sender, thread }) = worker.take() {
            drop(sender);
            before_join();
            let _ = thread.join();
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.close(|| {});
    }
}

impl TokenUsage {
    pub(super) fn dispatch(&self, job: impl FnOnce(&TokenUsage) + Send + 'static) {
        if let Some(writer) = &self.2 {
            let worker = writer
                .worker
                .read()
                .unwrap_or_else(|error| error.into_inner());
            if worker
                .as_ref()
                .is_none_or(|worker| worker.sender.try_send(Box::new(job)).is_err())
            {
                writer.dropped.fetch_add(1, Ordering::Relaxed);
            }
        } else {
            job(self);
        }
    }

    // Queries and deletion reconciliation already run on blocking workers.
    // A barrier makes their view include all preceding accepted observations.
    pub(super) fn flush(&self) -> Result<(), EngineError> {
        if let Some(writer) = &self.2 {
            let (sender, receiver) = mpsc::sync_channel(0);
            {
                let worker = writer
                    .worker
                    .read()
                    .unwrap_or_else(|error| error.into_inner());
                let Some(worker) = worker.as_ref() else {
                    return Ok(());
                };
                worker
                    .sender
                    .send(Box::new(move |_| {
                        let _ = sender.send(());
                    }))
                    .map_err(fail)?;
            }
            receiver.recv().map_err(fail)?;
        }
        Ok(())
    }

    #[cfg(feature = "ui-driver-hooks")]
    pub(crate) fn join_driver_writer(&self, before_join: impl FnOnce()) {
        if let Some(writer) = &self.2 {
            writer.close(before_join);
        }
    }

    #[cfg(feature = "ui-driver-hooks")]
    pub(crate) fn queue_driver_job(&self, job: impl FnOnce() + Send + 'static) {
        self.dispatch(move |_| job());
    }
}
