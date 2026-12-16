use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::{WatchEvent, WatchEventKind};

/// A logical interest. The directory containing an exact entry must already exist.
#[derive(Clone, PartialEq, Eq)]
pub enum Watch {
    Exact(PathBuf),
    Directory(PathBuf),
    Tree(PathBuf),
}

impl Watch {
    fn directory(&self) -> &Path {
        match self {
            Self::Exact(path) => path
                .parent()
                .expect("an exact entry must have a parent directory"),
            Self::Directory(path) | Self::Tree(path) => path,
        }
    }

    pub fn matches(&self, path: &Path) -> bool {
        match self {
            Self::Exact(target) => target.starts_with(path),
            Self::Directory(directory) => path == directory || path.parent() == Some(directory),
            Self::Tree(directory) => path.starts_with(directory),
        }
    }
}

pub(super) type Callback = dyn Fn(&WatchEvent, &Watch) + Send + Sync;

#[derive(Default)]
struct Directory {
    listeners: Vec<(Watch, Arc<Callback>)>,
    recursive: usize,
    removed: bool,
}

#[derive(Default)]
pub(super) struct Routes {
    directories: HashMap<PathBuf, Directory>,
    pub dirty: bool,
    pub stale: HashSet<PathBuf>,
}

impl Routes {
    pub fn insert(&mut self, watches: Vec<Watch>, callback: &Arc<Callback>) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        for watch in watches {
            let path = watch.directory();
            let directory = self.directories.entry(path.to_owned()).or_default();
            if !directory
                .listeners
                .last()
                .is_some_and(|(_, listener)| Arc::ptr_eq(listener, callback))
            {
                paths.push(path.to_owned());
            }
            if matches!(watch, Watch::Tree(_)) {
                self.dirty |= directory.recursive == 0;
                directory.recursive += 1;
            }
            // Only a new plan confirms that a removed directory exists again.
            self.dirty |= directory.listeners.is_empty() || directory.removed;
            directory.removed = false;
            directory.listeners.push((watch, callback.clone()));
        }
        paths
    }

    pub fn remove(&mut self, paths: &[PathBuf], callback: &Arc<Callback>) {
        for path in paths {
            let directory = self
                .directories
                .get_mut(path)
                .expect("a subscription retains its directories");
            directory.listeners.retain(|(watch, listener)| {
                if !Arc::ptr_eq(callback, listener) {
                    return true;
                }
                if matches!(watch, Watch::Tree(_)) {
                    directory.recursive -= 1;
                    self.dirty |= directory.recursive == 0;
                }
                false
            });
            if directory.listeners.is_empty() {
                self.directories.remove(path);
                self.dirty = true;
            }
        }
    }

    pub fn coverage(&self) -> HashMap<PathBuf, bool> {
        self.directories
            .iter()
            .filter(|(path, entry)| {
                !entry.removed
                    && !path.ancestors().skip(1).any(|parent| {
                        self.directories
                            .get(parent)
                            .is_some_and(|directory| directory.recursive > 0)
                    })
            })
            .map(|(path, directory)| (path.clone(), directory.recursive > 0))
            .collect()
    }

    pub fn invalidate(&mut self) {
        self.stale.extend(self.directories.keys().cloned());
        self.dirty = true;
    }

    pub fn affected(&self, roots: &HashSet<PathBuf>) -> Vec<(Watch, Arc<Callback>)> {
        self.directories
            .iter()
            .filter(|(path, _)| path.ancestors().any(|ancestor| roots.contains(ancestor)))
            .flat_map(|(_, directory)| directory.listeners.iter().cloned())
            .collect()
    }

    pub fn listeners(&mut self, event: &WatchEvent) -> Vec<(Watch, Arc<Callback>)> {
        if event.rescan || event.paths.is_empty() {
            return self
                .directories
                .values()
                .flat_map(|directory| directory.listeners.iter().cloned())
                .collect();
        }
        let mut visited = HashSet::new();
        let mut listeners = Vec::new();
        for path in &event.paths {
            if matches!(event.kind, WatchEventKind::Remove | WatchEventKind::Rename)
                && let Some(directory) = self.directories.get_mut(path)
            {
                directory.removed = true;
                self.stale.insert(path.clone());
                self.dirty = true;
            }
            for parent in path.ancestors() {
                if !visited.insert(parent) {
                    break;
                }
                if let Some(directory) = self.directories.get(parent) {
                    listeners.extend(
                        directory
                            .listeners
                            .iter()
                            .filter(|(watch, _)| event.paths.iter().any(|path| watch.matches(path)))
                            .cloned(),
                    );
                }
            }
        }
        listeners
    }
}
