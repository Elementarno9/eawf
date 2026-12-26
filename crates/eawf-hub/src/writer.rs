//! The writer of one repository inside the hub: the store's group-commit
//! writer thread behind its queue of 4,096 messages, and an acknowledger
//! thread that takes each record once its group is synced, applies it to
//! the entity index, tells the snapshot writer, publishes it on the
//! repository's bus, and only then answers the waiter. So no answer
//! precedes the sync of its record, and a read made after an answer sees
//! the record.
//!
//! The store answers records in the order they were queued, so the
//! acknowledger waits on them in that order and never holds an answer
//! that is ready behind one that is not.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::task::{Context, Poll};
use std::thread::{self, JoinHandle};

use eawf_model::keys::ProjectCode;
use eawf_store::error::StoreError;
use eawf_store::log::{Log, NewRecord};
use eawf_store::record::Record;
use eawf_store::writer::{Pending, Probe, Writer};
use tokio::sync::{oneshot, watch};

use crate::bus::Bus;
use crate::index::Index;

/// A probe of the store's writer thread chosen at run time; production
/// passes `Box::new(())`, a test one that orders or holds the steps.
pub struct BoxedProbe(pub Box<dyn Probe>);

impl Probe for BoxedProbe {
    fn appended(&mut self, file: &Path, record: &Record) {
        self.0.appended(file, record);
    }

    fn synced(&mut self, file: &Path) -> std::io::Result<()> {
        self.0.synced(file)
    }

    fn acknowledged(&mut self, record: &Record) {
        self.0.acknowledged(record);
    }
}

/// A queued record whose answer the acknowledger delivers.
struct Waiter {
    pending: Pending,
    answer: oneshot::Sender<Result<Record, StoreError>>,
}

/// The answer to one queued record: the record as written, once its group
/// is synced and the index holds it.
#[derive(Debug)]
#[must_use = "a record is acknowledged only through its answer"]
pub struct Acknowledgement(oneshot::Receiver<Result<Record, StoreError>>);

impl Future for Acknowledgement {
    /// The record as written; [`StoreError::GroupFailed`] when its group
    /// failed and was rolled back; the record's own refusal, such as
    /// [`StoreError::RecordTooLarge`]; and [`StoreError::WriterStopped`]
    /// when a writer thread ended before it answered.
    type Output = Result<Record, StoreError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0)
            .poll(cx)
            .map(|answer| answer.unwrap_or(Err(StoreError::WriterStopped)))
    }
}

/// The queue's two ends, taken together so the acknowledger meets records
/// in the order the store queued them.
#[derive(Debug)]
struct Queue {
    store: Writer,
    waiters: Sender<Waiter>,
}

/// The writer of one repository.
#[derive(Debug)]
pub struct RepoWriter {
    queue: Mutex<Queue>,
    acknowledger: JoinHandle<()>,
}

impl RepoWriter {
    /// Starts the store's writer thread on `log`, the log of the
    /// repository `project` whose main checkout is `root`, watched by
    /// `probe`, and the acknowledger, which applies each committed record
    /// to `index`, then sends a notice on `changes` and publishes the
    /// record on `bus`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] naming `root` when the system cannot
    /// start a thread.
    pub(crate) fn start(
        log: Log,
        project: &ProjectCode,
        root: &Path,
        probe: BoxedProbe,
        index: Arc<RwLock<Index>>,
        changes: watch::Sender<()>,
        bus: Arc<Bus>,
    ) -> Result<Self, StoreError> {
        let store = Writer::spawn(log, probe)?;
        let (waiters, queued) = mpsc::channel();
        let acknowledger = thread::Builder::new()
            .name(format!("ack-{project}"))
            .spawn(move || acknowledge(&queued, &index, &changes, &bus))
            .map_err(|error| StoreError::Io {
                path: root.to_path_buf(),
                reason: error.to_string(),
            })?;
        Ok(Self {
            queue: Mutex::new(Queue { store, waiters }),
            acknowledger,
        })
    }

    /// Queues `record` without waiting for the writer.
    ///
    /// Returns its [`Acknowledgement`], ready once the record's group is
    /// synced and the index holds the record.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Busy`] when the store's queue holds 4,096
    /// messages, and [`StoreError::WriterStopped`] when its thread ended;
    /// the record is not queued.
    pub fn submit(&self, record: NewRecord) -> Result<Acknowledgement, StoreError> {
        let queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        let pending = queue.store.submit(record)?;
        let (answer, acknowledgement) = oneshot::channel();
        queue
            .waiters
            .send(Waiter { pending, answer })
            .map_err(|_| StoreError::WriterStopped)?;
        Ok(Acknowledgement(acknowledgement))
    }

    /// Commits every queued record, answers its waiter, and ends both
    /// threads, which releases the store's writer lock.
    ///
    /// # Panics
    ///
    /// Resumes the panic of the store's writer thread, if it panicked.
    pub(crate) fn stop(self) {
        let Self {
            queue,
            acknowledger,
        } = self;
        let Queue { store, waiters } = queue.into_inner().unwrap_or_else(PoisonError::into_inner);
        store.stop();
        drop(waiters);
        // The acknowledger only waits and sends; a panic there cannot
        // leave a record unanswered that its dropped sender does not.
        let _ = acknowledger.join();
    }
}

/// The acknowledger: answers each waiter in queue order once its record
/// is synced, after the index holds the record, the snapshot writer is
/// told and the record is published on `bus`. Ends when the queue end is
/// dropped and every waiter is answered.
fn acknowledge(
    queued: &Receiver<Waiter>,
    index: &RwLock<Index>,
    changes: &watch::Sender<()>,
    bus: &Bus,
) {
    for Waiter { pending, answer } in queued {
        let outcome = pending.wait();
        if let Ok(record) = &outcome {
            index
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .apply(record.clone());
            changes.send_replace(());
            bus.publish(record);
        }
        // A waiter that dropped its answer needs none.
        let _ = answer.send(outcome);
    }
}
