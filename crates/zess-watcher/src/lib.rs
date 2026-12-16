mod backend;
mod dispatch;

use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::Result;
pub use backend::{NativeWatchBackend, WatchBackend, WatchEvent, WatchEventKind, WatchHandle};
pub use dispatch::Watch;
use dispatch::{Callback, Routes};

#[derive(Default)]
struct Physical {
    handle: Option<Box<dyn WatchHandle>>,
    paths: HashMap<PathBuf, bool>,
}

/// Shares one native watcher across a service's active subscriptions.
#[derive(Clone)]
pub struct WatchRegistry {
    backend: Arc<dyn WatchBackend>,
    physical: Arc<Mutex<Physical>>,
    routes: Arc<Mutex<Routes>>,
    error: Arc<Mutex<Option<anyhow::Error>>>,
}

impl WatchRegistry {
    pub fn new(backend: Arc<dyn WatchBackend>) -> Self {
        Self {
            backend,
            physical: Arc::default(),
            routes: Arc::default(),
            error: Arc::default(),
        }
    }

    pub fn subscribe(
        &self,
        watches: Vec<Watch>,
        callback: impl Fn(&WatchEvent, &Watch) + Send + Sync + 'static,
    ) -> Result<WatchLease> {
        let callback: Arc<Callback> = Arc::new(callback);
        let paths = self.routes.lock().unwrap().insert(watches, &callback);
        let lease = WatchLease {
            routes: self.routes.clone(),
            paths,
            callback,
        };
        self.reconcile()?;
        Ok(lease)
    }

    pub fn watched_paths(&self) -> usize {
        self.routes.lock().unwrap().coverage().len()
    }

    pub fn needs_reconcile(&self) -> bool {
        self.routes.lock().unwrap().dirty
    }

    pub fn take_error(&self) -> Option<anyhow::Error> {
        self.error.lock().unwrap().take()
    }

    fn create(&self) -> Result<Box<dyn WatchHandle>> {
        let routes = self.routes.clone();
        let error = self.error.clone();
        self.backend.create(Box::new(move |event| {
            let event = match event {
                Ok(event) if matches!(event.kind, WatchEventKind::Access) => return,
                Ok(event) => event,
                Err(cause) => {
                    *error.lock().unwrap() = Some(cause.context("filesystem watcher failed"));
                    routes.lock().unwrap().invalidate();
                    WatchEvent {
                        kind: WatchEventKind::Other,
                        paths: Vec::new(),
                        rescan: true,
                    }
                }
            };
            let listeners = routes.lock().unwrap().listeners(&event);
            for (watch, callback) in listeners {
                callback(&event, &watch);
            }
        }))
    }

    /// Synchronously applies pending changes to the native watcher.
    /// Native operations can wait for callbacks, so they must never run
    /// with the event routing table locked.
    pub fn reconcile(&self) -> Result<()> {
        let mut physical = self.physical.lock().unwrap();
        let (desired, stale) = {
            let mut routes = self.routes.lock().unwrap();
            if !routes.dirty {
                return Ok(());
            }
            routes.dirty = false;
            (routes.coverage(), std::mem::take(&mut routes.stale))
        };
        let mut narrowed = HashSet::new();
        let result = self.apply(&mut physical, desired, &stale, &mut narrowed);
        drop(physical);
        if !narrowed.is_empty() {
            // A write between removing a tree and attaching its remaining child
            // watches has no native event. Recheck only those subscriptions.
            let listeners = self.routes.lock().unwrap().affected(&narrowed);
            let event = WatchEvent {
                kind: WatchEventKind::Other,
                paths: Vec::new(),
                rescan: true,
            };
            for (watch, callback) in listeners {
                callback(&event, &watch);
            }
        }
        result
    }

    fn apply(
        &self,
        physical: &mut Physical,
        desired: HashMap<PathBuf, bool>,
        stale: &HashSet<PathBuf>,
        narrowed: &mut HashSet<PathBuf>,
    ) -> Result<()> {
        if desired.is_empty() {
            *physical = Physical::default();
            return Ok(());
        }
        if physical.handle.is_none() {
            physical.handle = Some(self.create()?);
        }
        let Physical { paths, handle } = physical;
        let handle = handle
            .as_mut()
            .expect("nonempty coverage requires a native watcher");
        let mut failure = None;
        paths.retain(|path, recursive| {
            if !stale.contains(path) {
                if desired.get(path) == Some(recursive) {
                    return true;
                }
                // inotify reuses child descriptors when walking a new parent.
                // Leave them installed while the recursive watch is added.
                if handle.merges_descendants()
                    && path
                        .ancestors()
                        .any(|root| desired.get(root) == Some(&true))
                {
                    return false;
                }
            }
            if let Err(error) = handle.unwatch(path) {
                failure.get_or_insert_with(|| {
                    error.context(format!("cannot unwatch {}", path.display()))
                });
                return true;
            }
            if *recursive {
                narrowed.insert(path.clone());
            }
            false
        });
        // Removing a recursive parent on Linux removes its descendants too.
        // Keep installing the other paths if one directory has disappeared.
        for (path, recursive) in desired {
            let Entry::Vacant(entry) = paths.entry(path) else {
                continue;
            };
            let path = entry.key();
            if let Err(error) = handle.watch(path, recursive) {
                failure.get_or_insert_with(|| {
                    error.context(format!("cannot watch {}", path.display()))
                });
            } else {
                entry.insert(recursive);
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

/// Dropping a subscription removes it from future event routing.
/// Callbacks already selected for delivery may still run.
/// A worker reconciles the remaining directory coverage on the next service poll.
pub struct WatchLease {
    routes: Arc<Mutex<Routes>>,
    paths: Vec<PathBuf>,
    callback: Arc<Callback>,
}

impl Drop for WatchLease {
    fn drop(&mut self) {
        self.routes
            .lock()
            .unwrap()
            .remove(&self.paths, &self.callback);
    }
}

#[cfg(test)]
mod tests;
