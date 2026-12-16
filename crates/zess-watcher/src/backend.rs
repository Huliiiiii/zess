use std::path::{Path, PathBuf};

use anyhow::Result;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

#[derive(Clone, Copy)]
pub enum WatchEventKind {
    Access,
    Create,
    Modify,
    ModifyData,
    Rename,
    Remove,
    Other,
}

pub struct WatchEvent {
    pub paths: Vec<PathBuf>,
    pub kind: WatchEventKind,
    pub rescan: bool,
}

impl From<Event> for WatchEvent {
    fn from(event: Event) -> Self {
        let rescan = event.need_rescan();
        let kind = match event.kind {
            EventKind::Access(_) => WatchEventKind::Access,
            EventKind::Create(_) => WatchEventKind::Create,
            EventKind::Modify(notify::event::ModifyKind::Name(_)) => WatchEventKind::Rename,
            EventKind::Modify(notify::event::ModifyKind::Data(_)) => WatchEventKind::ModifyData,
            EventKind::Modify(_) => WatchEventKind::Modify,
            EventKind::Remove(_) => WatchEventKind::Remove,
            EventKind::Any | EventKind::Other => WatchEventKind::Other,
        };
        Self {
            paths: event.paths,
            kind,
            rescan,
        }
    }
}

pub trait WatchHandle: Send {
    /// Whether adding a recursive root takes ownership of existing watches below it.
    fn merges_descendants(&self) -> bool {
        false
    }

    fn watch(&mut self, path: &Path, recursive: bool) -> Result<()>;
    fn unwatch(&mut self, path: &Path) -> Result<()>;
}

pub trait WatchBackend: Send + Sync {
    fn create(
        &self,
        callback: Box<dyn Fn(Result<WatchEvent>) + Send>,
    ) -> Result<Box<dyn WatchHandle>>;
}

pub struct NativeWatchBackend;

impl WatchBackend for NativeWatchBackend {
    fn create(
        &self,
        callback: Box<dyn Fn(Result<WatchEvent>) + Send>,
    ) -> Result<Box<dyn WatchHandle>> {
        // Query plans resolve links explicitly. Registering a second spelling of
        // the same directory can change the path reported for its inotify events.
        let watcher = RecommendedWatcher::new(
            move |event: notify::Result<Event>| {
                callback(event.map(WatchEvent::from).map_err(Into::into));
            },
            notify::Config::default().with_follow_symlinks(false),
        )?;
        Ok(Box::new(watcher))
    }
}

impl WatchHandle for RecommendedWatcher {
    fn merges_descendants(&self) -> bool {
        matches!(Self::kind(), notify::WatcherKind::Inotify)
    }

    fn watch(&mut self, path: &Path, recursive: bool) -> Result<()> {
        let mode = if recursive {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };
        if let Err(error) = Watcher::watch(self, path, mode) {
            // A recursive walk can fail after installing some of the tree.
            if recursive {
                let _ = Watcher::unwatch(self, path);
            }
            return Err(error.into());
        }
        Ok(())
    }

    fn unwatch(&mut self, path: &Path) -> Result<()> {
        match Watcher::unwatch(self, path) {
            Ok(()) => Ok(()),
            Err(error) if matches!(error.kind, notify::ErrorKind::WatchNotFound) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}
