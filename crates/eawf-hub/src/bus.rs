//! The event bus of one repository: carries each record the writer
//! commits, in commit order, to every subscription, and keeps the last
//! [`BUS_LIMIT`] of them so a resumed subscription catches up on what it
//! missed.
//!
//! Publishing never waits on a subscriber. Each subscription has its own
//! queue of [`SUBSCRIBER_QUEUE`] events; a subscription whose queue is full
//! when an event arrives is dropped instead, and its client resumes from
//! the last event it read. Every subscription ends when the bus does,
//! with its repository's writer.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use eawf_store::record::{Body, Payload, Record, StreamName};
use tokio::sync::mpsc::{self, error::TrySendError};

/// How many of the latest events the bus keeps for catch-up; a cursor
/// older than these is refused.
pub const BUS_LIMIT: usize = 1024;

/// How many events wait for one subscription before it is dropped.
pub const SUBSCRIBER_QUEUE: usize = 1024;

/// One committed record with its cursor.
#[derive(Debug)]
pub struct Event {
    /// The cursor: the record's stream and `seq`, such as `state:42`,
    /// which name it in the log for good, across hub restarts.
    pub event_id: String,
    /// The record as committed.
    pub record: Record,
}

/// A resumed subscription's cursor names no event the bus keeps: it is
/// older than the last [`BUS_LIMIT`] events, or the bus never saw it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "event {cursor} is not among the last {BUS_LIMIT} events; read the projection again and subscribe without since_event_id"
)]
pub struct CatchUpTooLarge {
    /// The cursor the subscription passed.
    pub cursor: String,
}

/// The bus of one repository.
#[derive(Debug, Default)]
pub struct Bus {
    inner: Mutex<Inner>,
}

/// The kept events and the queues of the live subscriptions, changed
/// together so a new subscription neither misses nor repeats an event.
#[derive(Debug, Default)]
struct Inner {
    kept: VecDeque<Arc<Event>>,
    subscribers: BTreeMap<u64, mpsc::Sender<Arc<Event>>>,
    next_subscriber: u64,
}

impl Bus {
    /// Publishes `record`, just committed, to every subscription and keeps
    /// it for catch-up. Never waits: a subscription whose queue is full is
    /// dropped.
    pub fn publish(&self, record: &Record) {
        let event = Arc::new(Event {
            event_id: event_id(record),
            record: record.clone(),
        });
        let mut inner = self.lock();
        if inner.kept.len() == BUS_LIMIT {
            inner.kept.pop_front();
        }
        inner.kept.push_back(Arc::clone(&event));
        inner.subscribers.retain(
            |subscriber, queue| match queue.try_send(Arc::clone(&event)) {
                Ok(()) => true,
                Err(TrySendError::Full(_)) => {
                    tracing::warn!(
                        subscriber,
                        event_id = %event.event_id,
                        "subscription fell {SUBSCRIBER_QUEUE} events behind and is dropped"
                    );
                    false
                }
                Err(TrySendError::Closed(_)) => false,
            },
        );
    }

    /// Opens a subscription to every event published from now on, and,
    /// when `since` names a kept event, returns the kept events after it
    /// as the backlog, oldest first. Without `since` the backlog is empty.
    ///
    /// # Errors
    ///
    /// Returns [`CatchUpTooLarge`] when `since` names no kept event.
    pub fn subscribe(
        self: &Arc<Self>,
        since: Option<&str>,
    ) -> Result<(Vec<Arc<Event>>, Subscription), CatchUpTooLarge> {
        let mut inner = self.lock();
        let backlog = match since {
            None => Vec::new(),
            Some(cursor) => {
                let at = inner
                    .kept
                    .iter()
                    .position(|event| event.event_id == cursor)
                    .ok_or_else(|| CatchUpTooLarge {
                        cursor: cursor.to_owned(),
                    })?;
                inner.kept.iter().skip(at + 1).cloned().collect()
            }
        };
        let (queue, events) = mpsc::channel(SUBSCRIBER_QUEUE);
        let id = inner.next_subscriber;
        inner.next_subscriber += 1;
        inner.subscribers.insert(id, queue);
        Ok((
            backlog,
            Subscription {
                id,
                bus: Arc::downgrade(self),
                events,
            },
        ))
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One live subscription; dropping it removes it from the bus. It does
/// not keep the bus alive, so a repository unloads with subscriptions
/// open.
#[derive(Debug)]
pub struct Subscription {
    id: u64,
    bus: Weak<Bus>,
    events: mpsc::Receiver<Arc<Event>>,
}

impl Subscription {
    /// Waits for the next event.
    ///
    /// Returns `None` once the bus dropped the subscription because its
    /// queue was full, or the bus itself ended with its repository's
    /// writer; the events published since are lost to it.
    pub async fn next(&mut self) -> Option<Arc<Event>> {
        self.events.recv().await
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if let Some(bus) = self.bus.upgrade() {
            bus.lock().subscribers.remove(&self.id);
        }
    }
}

/// Returns the cursor of `record`: its stream and its `seq`.
fn event_id(record: &Record) -> String {
    let stream = if let Payload::Inline(Body::SegmentOpen(open)) = &record.payload {
        open.stream
    } else {
        // Only `segment.open` has no stream of its own, taken above.
        record.payload.kind().stream().unwrap_or(StreamName::State)
    };
    let stream = match stream {
        StreamName::State => "state",
        StreamName::Run => "run",
    };
    format!("{stream}:{}", record.seq)
}
