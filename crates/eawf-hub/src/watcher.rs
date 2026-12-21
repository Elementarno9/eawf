//! The hub's one file watcher: a single watch instance shared by every
//! subscriber (each repository's git observer, the user configuration
//! file), read by one task on the hub runtime.
//!
//! A subscriber names directories and the entry names that matter in each;
//! a change to a matching entry wakes it through a channel that holds at
//! most one wake, so a burst of changes costs one wake. A subscriber that
//! is woken re-reads what it watches; the wake carries no detail.
//!
//! Hosts without a watcher (every host but Linux) cannot start one:
//! [`FileWatch::start`] answers [`io::ErrorKind::Unsupported`] and the
//! subscribers rely on re-checking what they watch when read.

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

#[cfg(target_os = "linux")]
use eawf_platform::watch::Event;
use eawf_platform::watch::{WatchId, Watcher};
use tokio::sync::mpsc;

/// The entry names of a watched directory whose changes wake the
/// subscriber.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Names {
    /// Every entry.
    Any,
    /// Only entries with one of these file names.
    Only(&'static [&'static str]),
}

impl Names {
    #[cfg(target_os = "linux")]
    fn matches(self, name: &std::ffi::OsStr) -> bool {
        match self {
            Self::Any => true,
            Self::Only(names) => names.iter().any(|wanted| *wanted == name),
        }
    }
}

/// The hub's watch instance. Clones share it.
#[derive(Debug, Clone)]
pub struct FileWatch {
    shared: Arc<Shared>,
}

/// A subscriber's directories and its wake. Dropping it removes every
/// watch no other subscriber shares.
#[derive(Debug)]
pub struct Subscription {
    shared: Arc<Shared>,
    id: u64,
}

#[derive(Debug)]
struct Shared {
    #[cfg(target_os = "linux")]
    os: tokio::io::unix::AsyncFd<Watcher>,
    #[cfg(not(target_os = "linux"))]
    os: Watcher,
    table: Mutex<Table>,
}

#[derive(Debug, Default)]
struct Table {
    next_id: u64,
    subscribers: HashMap<u64, Subscriber>,
    /// How many subscribers hold each watch: a watch is removed from the
    /// instance only when the last one lets go.
    holders: HashMap<WatchId, usize>,
}

#[derive(Debug)]
struct Subscriber {
    dirs: HashMap<PathBuf, (WatchId, Names)>,
    #[cfg_attr(
        not(target_os = "linux"),
        expect(dead_code, reason = "only the Linux read task wakes subscribers")
    )]
    wake: mpsc::Sender<()>,
}

impl Subscriber {
    #[cfg(target_os = "linux")]
    fn wake(&self) {
        // A full channel already holds a wake and a closed one has no
        // reader left; neither needs another.
        let _ = self.wake.try_send(());
    }
}

impl FileWatch {
    /// Opens the hub's watch instance and spawns the task that reads it on
    /// the current Tokio runtime, where the task lives until the runtime
    /// shuts down.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::Unsupported`] on a host without a watcher,
    /// and the operating system error when the instance cannot be opened
    /// or registered with the runtime.
    ///
    /// # Panics
    ///
    /// Panics outside a Tokio runtime with its I/O driver enabled, as
    /// [`tokio::spawn`] does.
    pub fn start() -> io::Result<Self> {
        let os = Watcher::new()?;
        // The constructor is deprecated because a borrowed descriptor
        // could close while registered; the watcher owns its descriptor
        // and closes it only when the registration is dropped with it.
        #[cfg(target_os = "linux")]
        #[expect(
            deprecated,
            reason = "the watcher owns its descriptor for the registration's lifetime"
        )]
        let os = tokio::io::unix::AsyncFd::with_interest(os, tokio::io::Interest::READABLE)?;
        let shared = Arc::new(Shared {
            os,
            table: Mutex::default(),
        });
        #[cfg(target_os = "linux")]
        tokio::spawn(read_events(Arc::clone(&shared)));
        Ok(Self { shared })
    }

    /// Adds a subscriber with no directories yet; give it some with
    /// [`Subscription::set_dirs`].
    ///
    /// Returns the subscription and the receiver of its wakes.
    #[must_use]
    pub fn subscribe(&self) -> (Subscription, mpsc::Receiver<()>) {
        let (wake, woken) = mpsc::channel(1);
        let mut table = self.shared.table();
        let id = table.next_id;
        table.next_id += 1;
        table.subscribers.insert(
            id,
            Subscriber {
                dirs: HashMap::new(),
                wake,
            },
        );
        drop(table);
        let subscription = Subscription {
            shared: Arc::clone(&self.shared),
            id,
        };
        (subscription, woken)
    }
}

impl Subscription {
    /// Makes `dirs` the subscriber's watched directories, each with the
    /// entry names that wake it, and returns how many are watched.
    ///
    /// A directory that does not exist is skipped: the subscriber watches
    /// its parent and sets its directories again once it appears. Any
    /// other directory the instance refuses, for example past the
    /// system's watch limit, is logged and skipped, and the subscriber
    /// relies on re-checking it when read.
    pub fn set_dirs(&self, dirs: Vec<(PathBuf, Names)>) -> usize {
        let mut table = self.shared.table();
        let Table {
            subscribers,
            holders,
            ..
        } = &mut *table;
        let Some(subscriber) = subscribers.get_mut(&self.id) else {
            return 0;
        };
        let mut kept = HashMap::with_capacity(dirs.len());
        for (dir, names) in dirs {
            if let Some((watch, _)) = subscriber.dirs.remove(&dir) {
                kept.insert(dir, (watch, names));
                continue;
            }
            match self.shared.watcher().add_dir(&dir) {
                Ok(watch) => {
                    *holders.entry(watch).or_default() += 1;
                    kept.insert(dir, (watch, names));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::warn!(dir = %dir.display(), %error, "directory not watched");
                }
            }
        }
        let dropped = std::mem::replace(&mut subscriber.dirs, kept);
        for (watch, _) in dropped.into_values() {
            self.shared.release(holders, watch);
        }
        subscriber.dirs.len()
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let mut table = self.shared.table();
        let Table {
            subscribers,
            holders,
            ..
        } = &mut *table;
        if let Some(subscriber) = subscribers.remove(&self.id) {
            for (watch, _) in subscriber.dirs.into_values() {
                self.shared.release(holders, watch);
            }
        }
    }
}

impl Shared {
    fn table(&self) -> MutexGuard<'_, Table> {
        // The table stays consistent across a panic of another holder:
        // every update is a whole insert or remove.
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn watcher(&self) -> &Watcher {
        #[cfg(target_os = "linux")]
        let os = self.os.get_ref();
        #[cfg(not(target_os = "linux"))]
        let os = &self.os;
        os
    }

    /// Drops one holder of `watch` and removes the watch with the last.
    fn release(&self, holders: &mut HashMap<WatchId, usize>, watch: WatchId) {
        let Some(count) = holders.get_mut(&watch) else {
            return;
        };
        *count -= 1;
        if *count == 0 {
            holders.remove(&watch);
            // A watch whose directory is already gone is removed by the
            // kernel; its Gone event is still queued.
            let _ = self.watcher().remove(watch);
        }
    }

    /// Wakes every subscriber an event concerns.
    #[cfg(target_os = "linux")]
    fn dispatch(&self, events: Vec<Event>) {
        let mut table = self.table();
        let Table {
            subscribers,
            holders,
            ..
        } = &mut *table;
        for event in events {
            match event {
                Event::Entry { watch, name } => {
                    for subscriber in subscribers.values() {
                        let wanted = subscriber
                            .dirs
                            .values()
                            .any(|&(held, names)| held == watch && names.matches(&name));
                        if wanted {
                            subscriber.wake();
                        }
                    }
                }
                Event::Gone(watch) => {
                    holders.remove(&watch);
                    for subscriber in subscribers.values_mut() {
                        let before = subscriber.dirs.len();
                        subscriber.dirs.retain(|_, (held, _)| *held != watch);
                        if subscriber.dirs.len() != before {
                            subscriber.wake();
                        }
                    }
                }
                Event::Overflow => {
                    tracing::warn!("file watch queue overflowed; every subscriber re-reads");
                    for subscriber in subscribers.values() {
                        subscriber.wake();
                    }
                }
            }
        }
    }
}

/// Reads the instance whenever it is readable and wakes the subscribers.
/// A read error other than an empty queue ends the task; subscribers keep
/// re-checking when read.
#[cfg(target_os = "linux")]
async fn read_events(shared: Arc<Shared>) {
    loop {
        let mut ready = match shared.os.readable().await {
            Ok(ready) => ready,
            Err(error) => {
                tracing::warn!(%error, "file watch stopped");
                return;
            }
        };
        match ready.try_io(|os| os.get_ref().read_events()) {
            Ok(Ok(events)) => shared.dispatch(events),
            Ok(Err(error)) => {
                tracing::warn!(%error, "file watch stopped");
                return;
            }
            // The queue is empty; readiness is cleared and the loop waits.
            Err(_would_block) => {}
        }
    }
}
