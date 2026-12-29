use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use zess_git::{ComparisonContent, GitWorktreeSnapshot};

use crate::filesystem::{FileOperation, Request, preview_file_text};
use crate::jobs::Cancellation;
use crate::query::{ComparisonFile, FileRead, IndexDocument, QueryRequest, QueryResult};

struct CancellableReader<'a> {
    file: Box<dyn Read + Send>,
    cancellation: &'a Cancellation,
}

impl Read for CancellableReader<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.cancellation.check().map_err(io::Error::other)?;
        self.file.read(bytes)
    }
}

#[cfg(test)]
type ReadHook = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Clone)]
pub(crate) struct Workspace {
    pub(crate) root: PathBuf,
    pub(crate) filesystem: std::sync::Arc<dyn zess_platform::FileSystem>,
    pub(crate) processes: std::sync::Arc<dyn zess_platform::ProcessRunner>,
    pub(crate) git_queries: std::sync::Arc<dyn zess_git::GitQueries>,
    pub(crate) git_colors: std::sync::Arc<std::sync::Mutex<crate::git_colors::GitColors>>,
    pub(crate) index_writer: std::sync::Arc<std::sync::Mutex<()>>,
    pub(crate) index_writes: crate::watcher::IndexWrites,
    pub(crate) comparison_revision: std::sync::Arc<AtomicU64>,
    #[cfg(test)]
    pub(crate) read_hook: Option<ReadHook>,
}

impl Workspace {
    pub(crate) fn open_cancellable<'a>(
        &self,
        path: &Path,
        cancellation: &'a Cancellation,
    ) -> io::Result<impl Read + 'a> {
        Ok(CancellableReader {
            file: self.filesystem.open_read(path)?,
            cancellation,
        })
    }

    pub(crate) fn invalidate_comparisons(&self) {
        self.comparison_revision.fetch_add(1, Ordering::Release);
    }

    pub(crate) fn write_git<T>(
        &self,
        execution: &Cancellation,
        affected_index_paths: Option<&[String]>,
        run: impl FnOnce(&zess_git::Repository) -> Result<T>,
    ) -> Result<crate::GitWrite<T>> {
        self.write_git_with_status(execution, affected_index_paths, run, |_, value, _| value)
    }

    pub(crate) fn write_git_with_status<T, U>(
        &self,
        execution: &Cancellation,
        affected_index_paths: Option<&[String]>,
        run: impl FnOnce(&zess_git::Repository) -> Result<T>,
        finish: impl FnOnce(&zess_git::Repository, T, Option<&GitWorktreeSnapshot>) -> U,
    ) -> Result<crate::GitWrite<U>> {
        let repository = self.repository()?;
        // Document staging and project patches can run on separate workers for one selection.
        let _writer = affected_index_paths.map(|_| self.index_writer.lock().unwrap());
        let pending = affected_index_paths.map(|_| self.index_writes.begin());
        let before = pending
            .as_ref()
            .and_then(|_| repository.git_index_inventory(execution).ok());
        let value = run(&repository);
        self.invalidate_comparisons();
        let value = value?;
        let covered = before
            .zip(affected_index_paths)
            .and_then(|(before, affected)| {
                repository
                    .verify_written_index(before, affected, execution)
                    .ok()
            });
        let git_worktree = repository.worktree_snapshot(execution);
        if let (Some(pending), Some(covered), Ok(_)) = (pending, covered, &git_worktree) {
            pending.observed(covered);
        }
        Ok(crate::GitWrite {
            value: finish(&repository, value, git_worktree.as_ref().ok()),
            git_worktree,
            index_paths: affected_index_paths.unwrap_or_default().to_vec(),
        })
    }

    fn index_document(&self, path: &Path) -> Result<bool> {
        Ok(path.starts_with(&self.root)
            && self.filesystem.canonicalize(path)? == path
            && self.filesystem.symlink_metadata(path)?.is_file())
    }

    pub(crate) fn is_index_document(&self, path: &Path) -> Result<bool> {
        match self.index_document(path) {
            Err(error)
                if error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                    matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    )
                }) =>
            {
                Ok(false)
            }
            result => result,
        }
    }

    pub(crate) fn validate_index_document(&self, path: &Path) -> Result<()> {
        anyhow::ensure!(
            self.index_document(path)?,
            "Git comparison requires a regular file in the workspace"
        );
        Ok(())
    }

    pub(crate) fn read_index_document(
        &self,
        path: &Path,
        cancellation: &Cancellation,
    ) -> Result<IndexDocument> {
        match self.index_document(path) {
            Ok(true) => Ok(IndexDocument::Present(
                self.repository()?.index_snapshot(path, cancellation)?,
            )),
            Ok(false) => bail!("Git comparison requires a regular file in the workspace"),
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) =>
            {
                Ok(IndexDocument::Deleted(
                    self.repository()?
                        .deleted_worktree_snapshot(path, cancellation)?,
                ))
            }
            Err(error) => Err(error),
        }
    }

    fn read_file(&self, path: &Path, cancellation: &Cancellation) -> Result<FileRead> {
        anyhow::ensure!(path.is_absolute(), "file read requires an absolute path");
        let file = match self.filesystem.read_text_file(path) {
            Ok((target, text)) => FileRead::Present { target, text },
            Err(error) if error.kind() == io::ErrorKind::NotFound => FileRead::Missing {
                error: anyhow::Error::new(error).context(format!("read {}", path.display())),
            },
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        };
        cancellation.check()?;
        Ok(file)
    }

    pub(crate) fn read_comparison_file(
        &self,
        path: &Path,
        cancellation: &Cancellation,
    ) -> Result<ComparisonFile> {
        let read = || -> Result<_> {
            let target = self.filesystem.canonicalize(path)?;
            anyhow::ensure!(
                target == path && target.starts_with(&self.root),
                "Git comparison requires a regular file in the workspace"
            );
            cancellation.check()?;
            let reader = self.open_cancellable(&target, cancellation)?;
            Ok(ComparisonContent::read_text(reader)?)
        };
        let contents = match read() {
            Ok(contents) => contents,
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
            {
                return Ok(ComparisonFile::Missing);
            }
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        };
        cancellation.check()?;
        Ok(match contents {
            ComparisonContent::Text(text) => {
                ComparisonFile::Text(helix_core::Rope::from_str(&text))
            }
            ComparisonContent::Binary => ComparisonFile::Binary,
        })
    }

    pub(crate) fn repository(&self) -> Result<zess_git::Repository> {
        zess_git::Repository::with_backends(
            &self.root,
            self.filesystem.clone(),
            self.git_queries.clone(),
        )
    }

    pub(crate) fn read_historical_snapshot(
        &self,
        commit: &str,
        path: &str,
        cancellation: &Cancellation,
    ) -> Result<QueryResult> {
        let blob = match self.repository()?.blob(commit, path, cancellation)? {
            zess_git::BlobRead::File(blob) => blob,
            zess_git::BlobRead::Missing => {
                return Ok(QueryResult::Unsupported {
                    message: "This file does not exist in this commit".into(),
                });
            }
            zess_git::BlobRead::UnsupportedObject => {
                return Ok(QueryResult::Unsupported {
                    message: "Preview unavailable for this Git object".into(),
                });
            }
            zess_git::BlobRead::TooLarge => {
                return Ok(QueryResult::Unsupported {
                    message: "Historical file exceeds the preview size limit".into(),
                });
            }
        };
        let text = match preview_file_text(path, &blob.bytes, false) {
            Ok(text) => text,
            Err(message) => {
                return Ok(QueryResult::Unsupported {
                    message: message.into(),
                });
            }
        };
        let snapshot = zess_plugin::FileSnapshot {
            id: zess_plugin::SnapshotId {
                repository: blob.repository,
                commit: blob.commit,
                path: blob.path,
                blob: blob.oid,
            },
            text: text.to_owned(),
        };
        cancellation.check()?;
        Ok(QueryResult::Snapshot { snapshot })
    }

    fn worktree_status(
        &self,
        cancellation: &Cancellation,
        progress: Option<&std::sync::mpsc::Sender<GitWorktreeSnapshot>>,
    ) -> Result<QueryResult> {
        let status = self
            .repository()?
            .worktree_status(cancellation, |snapshot| {
                if let Some(progress) = progress {
                    let _ = progress.send(snapshot.clone());
                }
                #[cfg(test)]
                if let Some(hook) = &self.read_hook {
                    hook("git.status");
                }
            })?;
        Ok(QueryResult::Status {
            snapshot: status.snapshot,
            line_count_error: status.line_count_error,
        })
    }

    pub(crate) fn query(
        &self,
        request: &QueryRequest,
        cancellation: &Cancellation,
    ) -> Result<QueryResult> {
        self.query_with_progress(request, cancellation, None)
    }

    pub(crate) fn query_with_progress(
        &self,
        request: &QueryRequest,
        cancellation: &Cancellation,
        status_progress: Option<&std::sync::mpsc::Sender<GitWorktreeSnapshot>>,
    ) -> Result<QueryResult> {
        cancellation.check()?;
        let result: Result<_> = match request {
            QueryRequest::ReadFile { path } => Ok(QueryResult::FileRead {
                file: self.read_file(path, cancellation)?,
            }),
            QueryRequest::ReadComparisonFile { path } => Ok(QueryResult::ComparisonFile(
                self.read_comparison_file(path, cancellation)?,
            )),
            QueryRequest::IndexDocument { target } => {
                let path = self.path(&target.path)?;
                let document = if let Some(original) = &target.original_path
                    && self.is_index_document(&path)?
                {
                    IndexDocument::Present(self.repository()?.renamed_index_snapshot(
                        &path,
                        original,
                        cancellation,
                    )?)
                } else {
                    self.read_index_document(&path, cancellation)?
                };
                Ok(QueryResult::IndexDocument(document))
            }
            QueryRequest::StagedDocument { target } => Ok(QueryResult::StagedDocument(
                self.repository()?.staged_diff(target, cancellation)?,
            )),
            QueryRequest::List { .. } | QueryRequest::Preview { .. } => {
                let (path, request) = Request::from_query(request)?;
                self.read_fs(path, cancellation)?.response(path, request)
            }
            QueryRequest::Search { pattern, start } => {
                self.search(pattern, start.as_ref(), cancellation)
            }
            QueryRequest::Status {} => self.worktree_status(cancellation, status_progress),
            QueryRequest::StatusCounts { snapshot } => {
                let status = self
                    .repository()?
                    .count_worktree_snapshot((**snapshot).clone(), cancellation)?;
                Ok(QueryResult::Status {
                    snapshot: status.snapshot,
                    line_count_error: status.line_count_error,
                })
            }
            QueryRequest::GitDecorations {} => {
                let (entries, path_warning) = self.repository()?.decorations(cancellation)?;
                #[cfg(test)]
                if let Some(hook) = &self.read_hook {
                    hook("git.decorations");
                }
                Ok(QueryResult::GitDecorations {
                    entries,
                    path_warning,
                })
            }
            QueryRequest::Diff {
                path,
                original_path,
                side,
            } => Ok(QueryResult::Diff {
                path: path.clone(),
                text: self.repository()?.diff(
                    path,
                    original_path.as_deref(),
                    *side,
                    cancellation,
                )?,
            }),
            QueryRequest::DiffFiles {
                source,
                files,
                render,
            } => self.query_diff_files(source, files, render.as_ref(), cancellation),
            QueryRequest::Log {} => Ok(QueryResult::Log {
                commits: self.repository()?.log(cancellation)?,
            }),
            QueryRequest::CommitFiles { commit } => Ok(QueryResult::CommitFiles(
                self.repository()?.commit_file_list(commit, cancellation)?,
            )),
            QueryRequest::CommitDiff {
                commit,
                path,
                original_path,
            } => Ok(QueryResult::Diff {
                path: path.clone(),
                text: self.repository()?.commit_diff(
                    commit,
                    path,
                    original_path.as_deref(),
                    cancellation,
                )?,
            }),
            QueryRequest::Blob { commit, path } => {
                return self.read_historical_snapshot(commit, path, cancellation);
            }
        };
        let result = result?;
        if matches!(
            request,
            QueryRequest::Status {}
                | QueryRequest::Diff { .. }
                | QueryRequest::DiffFiles { .. }
                | QueryRequest::CommitFiles { .. }
                | QueryRequest::CommitDiff { .. }
        ) {
            // Color configuration is optional. Keep the last palette if it cannot be read.
            let _ = self.refresh_git_colors(cancellation);
        }
        cancellation.check()?;
        Ok(result)
    }

    fn query_diff_files(
        &self,
        source: &zess_git::DiffSource,
        files: &[zess_git::DiffTarget],
        render: Option<&zess_git::DiffRenderOptions>,
        cancellation: &Cancellation,
    ) -> Result<QueryResult> {
        let repository = self.repository()?;
        let diff = if let Some(render) = render {
            repository.diff_files(source, files, render, cancellation)?
        } else {
            repository.diff_files_raw(source, files, cancellation)?
        };
        Ok(QueryResult::GitDiff { diff })
    }

    pub(crate) fn path(&self, relative: &str) -> Result<PathBuf> {
        self.filesystem
            .workspace_path(&self.root, Path::new(relative))
    }

    pub(crate) fn validate_operations(&self, operations: &[FileOperation]) -> Result<()> {
        let mut prior: Vec<&FileOperation> = Vec::new();

        for operation in operations {
            let relative = operation.path();
            let path = self.path(relative)?;

            if path == self.root {
                bail!("the workspace root cannot be changed");
            }

            let exists = self.virtual_kind(relative, &prior)?;
            if let (Some(expected), Some(actual)) = (operation.expected_directory(), exists)
                && actual != expected
            {
                bail!("path kind changed: {relative}");
            }

            match operation {
                FileOperation::Create { .. } => {
                    if exists.is_some() {
                        bail!("path already exists: {relative}");
                    }

                    self.validate_parent(relative, &prior)?;
                }
                FileOperation::Rename { to, .. } => {
                    if exists.is_none() {
                        bail!("path does not exist: {relative}");
                    }

                    let destination = self.path(to)?;

                    if destination == self.root || destination.starts_with(&path) {
                        bail!("cannot move a path into itself: {relative}");
                    }

                    if self.virtual_kind(to, &prior)?.is_some() {
                        bail!("destination already exists: {to}");
                    }

                    self.validate_parent(to, &prior)?;
                }
                FileOperation::Delete { .. } => {
                    if exists.is_none() {
                        bail!("path does not exist: {relative}");
                    }
                }
            }

            prior.push(operation);
        }

        Ok(())
    }

    fn validate_parent(&self, relative: &str, prior: &[&FileOperation]) -> Result<()> {
        let parent = Path::new(relative)
            .parent()
            .unwrap_or_else(|| Path::new(""));
        let parent = parent.to_str().context("path is not UTF-8")?;

        if self.virtual_kind(parent, prior)? != Some(true) {
            bail!("parent directory does not exist: {parent}");
        }

        Ok(())
    }

    fn virtual_kind(&self, relative: &str, prior: &[&FileOperation]) -> Result<Option<bool>> {
        let mut path = PathBuf::from(relative);

        for operation in prior.iter().rev() {
            let source = Path::new(operation.path());

            match operation {
                FileOperation::Create { directory, .. } if path == source => {
                    return Ok(Some(*directory));
                }
                FileOperation::Delete { .. } if path.starts_with(source) => return Ok(None),
                FileOperation::Rename { to, .. } => {
                    let destination = Path::new(to);

                    if let Ok(suffix) = path.strip_prefix(destination) {
                        path = source.join(suffix);
                    } else if path.starts_with(source) {
                        return Ok(None);
                    }
                }
                _ => {}
            }
        }

        match self
            .filesystem
            .symlink_metadata(&self.path(path.to_str().context("path is not UTF-8")?)?)
        {
            Ok(metadata) => Ok(Some(metadata.is_dir())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn apply_operation(&self, operation: &FileOperation) -> Result<()> {
        let path = self.path(operation.path())?;
        if let Some(expected) = operation.expected_directory()
            && self
                .filesystem
                .symlink_metadata(&path)
                .with_context(|| format!("inspect {}", path.display()))?
                .is_dir()
                != expected
        {
            bail!("path kind changed: {}", operation.path());
        }

        match operation {
            FileOperation::Create { directory, .. } => {
                if *directory {
                    self.filesystem
                        .create_dir(&path)
                        .with_context(|| format!("create directory {}", path.display()))?;
                } else {
                    self.filesystem
                        .create_new(&path)
                        .with_context(|| format!("create file {}", path.display()))?;
                }
            }
            FileOperation::Rename { to, .. } => {
                let to = self.path(to)?;

                if self.filesystem.try_exists(&to)? || self.filesystem.symlink_metadata(&to).is_ok()
                {
                    bail!("destination already exists");
                }

                self.filesystem
                    .rename(&path, &to)
                    .with_context(|| format!("rename {} to {}", path.display(), to.display()))?;
            }
            FileOperation::Delete { directory, .. } => {
                if *directory {
                    self.filesystem
                        .remove_dir_all(&path)
                        .with_context(|| format!("delete directory {}", path.display()))?;
                } else {
                    self.filesystem
                        .remove_file(&path)
                        .with_context(|| format!("delete file {}", path.display()))?;
                }
            }
        }

        Ok(())
    }
}
