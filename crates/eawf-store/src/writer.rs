//! The group-commit writer: one thread per repository carries every
//! mutation into the log and acknowledges a record only after the sync
//! that made it durable.
//!
//! One sync per record drains about 90 records per second on a btrfs disk,
//! so the writer collects a group of up to 256 messages, or what arrives
//! within 5 ms of the first, writes every record of the group, syncs each
//! touched segment file once, then answers every waiter. A queue of 4,096
//! messages bounds the backlog; a submission past it is refused as busy.
//! The thread and its queue are std only: the hub wraps them in its own
//! task.

use std::io;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use eawf_model::keys::ProjectCode;

use crate::error::StoreError;
use crate::log::{Clock, Log, NewRecord};
use crate::record::Record;

/// The messages the queue holds; one more is refused as busy.
const QUEUE_CAPACITY: usize = 4_096;

/// The most messages in one group.
const GROUP_MAX: usize = 256;

/// The longest a group waits for more messages after its first.
const GROUP_WAIT: Duration = Duration::from_millis(5);

/// The steps of the writer thread, reported to a test that orders them,
/// holds a sync or fails one. Production passes `()`, which does nothing.
pub trait Probe: Send + 'static {
    /// Called once the lines of `record` are written to `file`, unsynced.
    fn appended(&mut self, _file: &Path, _record: &Record) {}

    /// Called once `file` is synced and before the group is acknowledged;
    /// it may block, which holds the writer, and an error fails the group
    /// as a failed sync would.
    ///
    /// # Errors
    ///
    /// Returns the error the group fails with.
    fn synced(&mut self, _file: &Path) -> io::Result<()> {
        Ok(())
    }

    /// Called just before the waiter of `record` is answered with it.
    fn acknowledged(&mut self, _record: &Record) {}
}

impl Probe for () {}

/// The answer a waiter receives.
type Reply = SyncSender<Result<Record, StoreError>>;

/// One queued mutation and where its answer goes.
struct Message {
    record: NewRecord,
    reply: Reply,
}

/// A queued record's answer, ready once its group is synced or failed.
#[derive(Debug)]
#[must_use = "a record is acknowledged only through its wait"]
pub struct Pending(Receiver<Result<Record, StoreError>>);

impl Pending {
    /// Blocks until the record's group is synced or failed.
    ///
    /// Returns the record as written, once the sync of its segment file
    /// has returned.
    ///
    /// # Errors
    ///
    /// Returns the record's own refusal from [`Log::append`] before
    /// anything is written, such as [`StoreError::RecordTooLarge`];
    /// [`StoreError::GroupFailed`] when its group failed to write or sync
    /// and was rolled back; and [`StoreError::WriterStopped`] when the
    /// writer thread panicked first.
    pub fn wait(self) -> Result<Record, StoreError> {
        self.0.recv().unwrap_or(Err(StoreError::WriterStopped))
    }
}

/// The handle of one repository's writer thread, which owns its [`Log`].
///
/// Dropping the handle without [`Writer::stop`] lets the thread finish
/// the queue and end on its own.
#[derive(Debug)]
pub struct Writer {
    project: ProjectCode,
    queue: SyncSender<Message>,
    thread: JoinHandle<()>,
}

impl Writer {
    /// Starts the writer thread of `log`, which holds the log, and with it
    /// the store's writer lock, until the writer stops. `probe` sees each
    /// step of the thread; production passes `()`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] naming the log folder when the system
    /// cannot start a thread.
    pub fn spawn<C, P>(log: Log<C>, probe: P) -> Result<Self, StoreError>
    where
        C: Clock + Send + 'static,
        P: Probe,
    {
        let project = log.project().clone();
        let log_dir = log.log_dir().to_path_buf();
        let (queue, messages) = mpsc::sync_channel(QUEUE_CAPACITY);
        let thread = thread::Builder::new()
            .name(format!("writer-{project}"))
            .spawn(move || run(log, probe, &messages))
            .map_err(|e| StoreError::io(&log_dir, &e))?;
        Ok(Self {
            project,
            queue,
            thread,
        })
    }

    /// Queues `record` without waiting for the writer.
    ///
    /// Returns the [`Pending`] answer, which is ready once the record's
    /// group is synced.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Busy`] when the queue is full, and
    /// [`StoreError::WriterStopped`] when the writer thread panicked; the
    /// record is not queued.
    pub fn submit(&self, record: NewRecord) -> Result<Pending, StoreError> {
        let (reply, answer) = mpsc::sync_channel(1);
        match self.queue.try_send(Message { record, reply }) {
            Ok(()) => Ok(Pending(answer)),
            Err(TrySendError::Full(_)) => Err(StoreError::Busy {
                project: self.project.clone(),
            }),
            Err(TrySendError::Disconnected(_)) => Err(StoreError::WriterStopped),
        }
    }

    /// Closes the queue, waits until the thread has committed every queued
    /// record and ended, and releases the log with its lock.
    ///
    /// # Panics
    ///
    /// Resumes the writer thread's panic, if it panicked.
    pub fn stop(self) {
        let Self { queue, thread, .. } = self;
        drop(queue);
        if let Err(panic) = thread.join() {
            std::panic::resume_unwind(panic);
        }
    }
}

/// The writer thread: one group per pass until the queue is closed and
/// empty.
fn run<C: Clock>(mut log: Log<C>, mut probe: impl Probe, messages: &Receiver<Message>) {
    while let Ok(first) = messages.recv() {
        let deadline = Instant::now() + GROUP_WAIT;
        let mut group = vec![first];
        while group.len() < GROUP_MAX {
            let next = match deadline.checked_duration_since(Instant::now()) {
                Some(left) => messages.recv_timeout(left),
                None => messages.try_recv().map_err(|_| RecvTimeoutError::Timeout),
            };
            match next {
                Ok(message) => group.push(message),
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => break,
            }
        }
        commit(&mut log, &mut probe, group);
    }
}

/// Writes every record of `group`, syncs each touched file once, then
/// answers every waiter: a refused record with its refusal, the rest with
/// their record, or with [`StoreError::GroupFailed`] after a rollback
/// when a write or sync failed.
fn commit<C: Clock>(log: &mut Log<C>, probe: &mut impl Probe, group: Vec<Message>) {
    let mut written = Vec::with_capacity(group.len());
    let mut unwritten = Vec::new();
    let mut failure = None;
    for Message { record, reply } in group {
        if failure.is_some() {
            unwritten.push(reply);
            continue;
        }
        let prepared = match log.prepare(record) {
            Ok(prepared) => prepared,
            Err(refusal) => {
                // A waiter that dropped its answer needs none.
                let _ = reply.send(Err(refusal));
                continue;
            }
        };
        let path = prepared.path.clone();
        match log.write(prepared) {
            Ok(record) => {
                probe.appended(&path, &record);
                written.push((record, reply));
            }
            Err(error) => {
                failure = Some(error);
                unwritten.push(reply);
            }
        }
    }
    let outcome = match failure {
        Some(error) => Err(error),
        None => log.sync(|file| probe.synced(file)),
    };
    match outcome {
        Ok(()) => {
            for (record, reply) in written {
                probe.acknowledged(&record);
                let _ = reply.send(Ok(record));
            }
        }
        Err(cause) => {
            log.rollback();
            let failed = StoreError::GroupFailed {
                cause: Box::new(cause),
            };
            for reply in written.into_iter().map(|(_, reply)| reply).chain(unwritten) {
                let _ = reply.send(Err(failed.clone()));
            }
        }
    }
}
