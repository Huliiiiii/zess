mod patch;

use std::{
    ops::ControlFlow,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Result, bail};
use gix::{
    ObjectId,
    bstr::ByteSlice,
    diff::blob::{self, InternedInput, ResourceKind, platform::prepare_diff::Operation},
    error::ResultExt,
    object::tree::diff::Change as TreeChange,
    objs::tree::{EntryKind, EntryMode},
};

use crate::{
    CommitFile, CommitFileList, CommitFileStatus, Execution, LineStats, NativeGitQueries,
    path_warning, queries::gix_repository,
};

#[derive(Clone, Copy)]
pub(super) struct Entry {
    pub(super) id: ObjectId,
    pub(super) mode: EntryMode,
}

struct Change {
    path: String,
    original_path: Option<String>,
    status: CommitFileStatus,
    old: Option<Entry>,
    new: Option<Entry>,
}

impl Change {
    fn from_tree(change: TreeChange<'_, '_, '_>) -> Option<Self> {
        let path = change.location().to_str().ok()?.to_owned();
        let entry = Entry {
            id: change.id().detach(),
            mode: change.entry_mode(),
        };
        let mut original_path = None;
        let (old, new, status) = match change {
            TreeChange::Addition { .. } => (None, Some(entry), CommitFileStatus::Added),
            TreeChange::Deletion { .. } => (Some(entry), None, CommitFileStatus::Deleted),
            TreeChange::Modification {
                previous_id,
                previous_entry_mode,
                ..
            } => {
                let old = Entry {
                    id: previous_id.detach(),
                    mode: previous_entry_mode,
                };
                let status = if old.mode.is_link() != entry.mode.is_link()
                    || old.mode.is_commit() != entry.mode.is_commit()
                {
                    CommitFileStatus::TypeChanged
                } else {
                    CommitFileStatus::Modified {
                        dissimilarity: None,
                    }
                };
                (Some(old), Some(entry), status)
            }
            TreeChange::Rewrite {
                source_location,
                source_id,
                source_entry_mode,
                diff,
                copy,
                ..
            } => {
                original_path = Some(source_location.to_str().ok()?.to_owned());
                let old = Entry {
                    id: source_id.detach(),
                    mode: source_entry_mode,
                };
                let similarity = diff.map_or(100, |stats| (stats.similarity * 100.0) as u8);
                let status = if copy {
                    CommitFileStatus::Copied { similarity }
                } else {
                    CommitFileStatus::Renamed { similarity }
                };
                (Some(old), Some(entry), status)
            }
        };
        Some(Self {
            path,
            original_path,
            status,
            old,
            new,
        })
    }

    fn old_path(&self) -> &str {
        self.original_path.as_deref().unwrap_or(&self.path)
    }
}

// Keep only the immutable tree comparison, not the blob buffers used for rename detection.
pub(super) struct Changes {
    pub(super) root: PathBuf,
    pub(super) git_dir: PathBuf,
    oid: ObjectId,
    parent: Option<ObjectId>,
    prefix: String,
    files: Vec<Change>,
    skipped: usize,
}

impl Changes {
    fn read(
        repository: &gix::Repository,
        root: &Path,
        prefix: &Path,
        oid: ObjectId,
        cache: &mut blob::Platform,
        cancellation: &dyn Execution,
    ) -> Result<Self> {
        let commit = repository.find_commit(oid)?;
        let parent = commit.parent_ids().next().map(gix::Id::detach);
        let subtree = |commit: gix::Commit<'_>| -> Result<_> {
            let tree = repository.find_tree(commit.tree_id()?)?;
            if prefix.as_os_str().is_empty() {
                return Ok(tree);
            }
            let Some(entry) = tree
                .lookup_entry_by_path(prefix)?
                .filter(|entry| entry.mode().is_tree())
            else {
                return Ok(repository.empty_tree());
            };
            Ok(repository.find_tree(entry.object_id())?)
        };
        let old = if let Some(parent) = parent {
            subtree(repository.find_commit(parent)?)?
        } else {
            repository.empty_tree()
        };
        let new = subtree(commit)?;
        let mut files = Vec::new();
        let mut skipped = 0;
        let mut comparison = old.changes()?;
        // The historical queries explicitly request rename detection (-M), even when
        // disabled by default in the repository. Respect the configured candidate limit.
        let mut rewrites = gix::diff::Rewrites {
            track_empty: true,
            ..Default::default()
        };
        if let Some(limit) = repository.config_snapshot().integer("diff.renameLimit") {
            rewrites.limit = usize::try_from(limit)?;
        }
        comparison.options(|options| {
            options.track_rewrites(Some(rewrites));
        });
        comparison.for_each_to_obtain_tree_with_cache(&new, cache, |change| {
            if cancellation.check().is_err() {
                return Ok(ControlFlow::Break(()));
            }
            if !change.entry_mode().is_tree() {
                if let Some(file) = Change::from_tree(change) {
                    files.push(file);
                } else {
                    skipped += 1;
                }
            }
            Ok(ControlFlow::Continue(()))
        })?;
        cancellation.check()?;
        files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        let prefix = gix::path::to_unix_separators_on_windows(gix::path::into_bstr(prefix)?);
        let prefix = if prefix.is_empty() {
            String::new()
        } else {
            format!("{}/", prefix.to_str()?)
        };
        Ok(Self {
            root: root.to_owned(),
            git_dir: repository.git_dir().to_owned(),
            oid,
            parent,
            prefix,
            files,
            skipped,
        })
    }

    fn file(&self, path: &str) -> Option<&Change> {
        let index = self
            .files
            .binary_search_by(|file| file.path.as_str().cmp(path))
            .ok()?;
        Some(&self.files[index])
    }

    pub(super) fn entry(&self, oid: ObjectId, path: &str) -> Option<Entry> {
        if oid == self.oid {
            self.file(path)?.new
        } else if Some(oid) == self.parent {
            self.files.iter().find(|file| file.old_path() == path)?.old
        } else {
            None
        }
    }
}

pub struct CommitComparison {
    repository: gix::Repository,
    changes: Arc<Changes>,
    cache: blob::Platform,
}

impl CommitComparison {
    pub(super) fn open(
        queries: &NativeGitQueries,
        root: &Path,
        oid: &str,
        cancellation: &dyn Execution,
    ) -> Result<Self> {
        cancellation.check()?;
        let oid = ObjectId::from_hex(oid.as_bytes())?;
        let (repository, worktree) = gix_repository(root, queries.file_system.as_ref())?;
        let mut cache = repository.diff_resource_cache_for_tree_diff()?;
        // In gix-diff 0.70 a textconv command suppresses binary detection even in
        // ToGit mode. Both rename detection and raw diffs compare unconverted blobs.
        if cache
            .filter
            .drivers()
            .iter()
            .any(|driver| driver.binary_to_text_command.is_some())
        {
            let filter = cache.filter;
            let mut drivers = filter.drivers().to_vec();
            for driver in &mut drivers {
                driver.binary_to_text_command = None;
            }
            cache.filter = blob::Pipeline::new(
                filter.roots,
                filter.worktree_filter,
                drivers,
                filter.options,
            );
        }
        let cached = queries
            .history
            .lock()
            .unwrap()
            .as_ref()
            .filter(|changes| {
                changes.root == root
                    && changes.git_dir == repository.git_dir()
                    && changes.oid == oid
            })
            .cloned();
        let changes = if let Some(changes) = cached {
            changes
        } else {
            let worktree = worktree.as_deref().unwrap_or(repository.git_dir());
            let worktree = queries.file_system.canonicalize(worktree)?;
            let prefix = root.strip_prefix(&worktree)?;
            let changes = Arc::new(Changes::read(
                &repository,
                root,
                prefix,
                oid,
                &mut cache,
                cancellation,
            )?);
            *queries.history.lock().unwrap() = Some(changes.clone());
            changes
        };
        cancellation.check()?;
        Ok(Self {
            repository,
            changes,
            cache,
        })
    }

    pub(super) fn parent(&self) -> Option<String> {
        self.changes.parent.map(|id| id.to_string())
    }

    pub(super) fn file_list(mut self, cancellation: &impl Execution) -> Result<CommitFileList> {
        let mut files = Vec::with_capacity(self.changes.files.len());
        let mut line_count_error = None;
        let changes = Arc::clone(&self.changes);
        for change in &changes.files {
            cancellation.check()?;
            let stats = if line_count_error.is_some() {
                None
            } else {
                match self.compare(change, None) {
                    Ok(stats) => stats,
                    Err(error) => {
                        line_count_error = Some(error.context(format!(
                            "count changed lines in commit {}",
                            self.changes.oid
                        )));
                        None
                    }
                }
            };
            files.push(CommitFile {
                path: change.path.clone(),
                status: change.status,
                original_path: change.original_path.clone(),
                additions: stats.map(|stats| stats.additions),
                deletions: stats.map(|stats| stats.deletions),
            });
        }
        cancellation.check()?;
        if line_count_error.is_some() {
            for file in &mut files {
                file.additions = None;
                file.deletions = None;
            }
        }
        Ok(CommitFileList {
            files,
            path_warning: path_warning(self.changes.skipped),
            line_count_error,
        })
    }

    pub(super) fn patch(&mut self, path: &str, original: Option<&str>) -> Result<String> {
        // The caller has already rejected absolute paths and parent components.
        let tree_path = |path: &str| {
            path.split(std::path::is_separator)
                .filter(|part| !matches!(*part, "" | "."))
                .collect::<Vec<_>>()
                .join("/")
        };
        let changes = Arc::clone(&self.changes);
        let Some(change) = changes.file(&tree_path(path)) else {
            return Ok(String::new());
        };
        if let Some(original) = original
            && tree_path(original) != change.old_path()
        {
            bail!("Git comparison does not match the requested original path");
        }
        let mut output = String::new();
        self.compare(change, Some(&mut output))?;
        Ok(output)
    }

    fn compare(
        &mut self,
        change: &Change,
        mut output: Option<&mut String>,
    ) -> Result<Option<LineStats>> {
        if matches!(change.status, CommitFileStatus::TypeChanged) {
            let removed = Change {
                path: change.path.clone(),
                original_path: None,
                old: change.old,
                new: None,
                status: CommitFileStatus::Deleted,
            };
            let added = Change {
                path: change.path.clone(),
                original_path: None,
                old: None,
                new: change.new,
                status: CommitFileStatus::Added,
            };
            let before = self.compare(&removed, output.as_deref_mut())?;
            let after = self.compare(&added, output)?;
            return Ok(before.zip(after).map(|(before, after)| LineStats {
                additions: after.additions,
                deletions: before.deletions,
            }));
        }
        let prefix = &self.changes.prefix;
        let gitlinks;
        let (input, algorithm) = if change
            .old
            .or(change.new)
            .is_some_and(|entry| entry.mode.is_commit())
        {
            let line = |entry: Option<Entry>| {
                entry.map_or_else(String::new, |entry| {
                    format!("Subproject commit {}\n", entry.id)
                })
            };
            gitlinks = (line(change.old), line(change.new));
            let input = InternedInput::new(gitlinks.0.as_bytes(), gitlinks.1.as_bytes());
            (input, blob::Algorithm::default())
        } else {
            self.cache.clear_resource_cache_keep_allocation();
            for (side, entry, path) in [
                (ResourceKind::OldOrSource, change.old, change.old_path()),
                (
                    ResourceKind::NewOrDestination,
                    change.new,
                    change.path.as_str(),
                ),
            ] {
                let entry = entry.unwrap_or(Entry {
                    id: ObjectId::null(self.repository.object_hash()),
                    mode: EntryKind::Blob.into(),
                });
                self.cache
                    .set_resource(
                        entry.id,
                        entry.mode.kind(),
                        format!("{prefix}{path}").as_bytes().as_bstr(),
                        side,
                        &self.repository,
                    )
                    .or_error()?;
            }
            let prepared = self.cache.prepare_diff().or_error()?;
            let Operation::InternalDiff { algorithm } = prepared.operation else {
                if let Some(output) = output {
                    output.push_str(&patch::render(change, None, prefix, &self.repository)?);
                }
                return Ok(None);
            };
            // Line terminators participate in both the counts and the displayed patch.
            let input =
                InternedInput::new(prepared.old.intern_source(), prepared.new.intern_source());
            (input, algorithm)
        };
        let diff = blob::diff_with_slider_heuristics(algorithm, &input);
        if let Some(output) = output {
            output.push_str(&patch::render(
                change,
                Some((&input, &diff)),
                prefix,
                &self.repository,
            )?);
        }
        Ok(Some(LineStats {
            additions: u64::from(diff.count_additions()),
            deletions: u64::from(diff.count_removals()),
        }))
    }
}
