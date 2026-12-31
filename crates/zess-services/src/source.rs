use std::{path::PathBuf, sync::mpsc::TryRecvError};

use anyhow::{Context, Result, bail, ensure};
use helix_core::Rope;
use zess_git::ComparisonContent;
use zess_plugin::{FileSnapshot, IndexRepresentation, SelectedLines, SnapshotId, SourceRevision};

use crate::{
    Cancellation, ComparisonFile, IndexDocument, Job, JobScheduler, NativeServices, QueryResult,
    Workspace,
};

pub enum SourceLocation {
    Live(PathBuf),
    File { path: PathBuf, contents: Rope },
    Snapshot(FileSnapshot),
}

pub struct SourceTask(Job<Result<(SelectedLines, SourceLocation)>>);

impl SourceTask {
    pub fn poll(&self) -> Result<Option<(SelectedLines, SourceLocation)>> {
        match self.0.result.try_recv() {
            Ok(result) => result.map(Some),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => bail!("source worker stopped"),
        }
    }
}

impl Drop for SourceTask {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl NativeServices {
    pub fn start_source_lookup(
        &mut self,
        quote: SelectedLines,
        live_document: bool,
    ) -> Result<SourceTask> {
        quote.validate()?;
        if self.scheduler.is_none() {
            self.scheduler = Some(JobScheduler::new(&self.workspace)?);
        }
        let task = self
            .scheduler
            .as_ref()
            .unwrap()
            .start_task(move |workspace, cancellation| {
                let source = workspace.locate_source(&quote.source, live_document, cancellation)?;
                if let SourceLocation::Snapshot(snapshot) = &source {
                    let mut lines = snapshot
                        .text
                        .split_inclusive('\n')
                        .skip(quote.start_line - 1);
                    ensure!(
                        quote
                            .code
                            .split_inclusive('\n')
                            .all(|line| lines.next() == Some(line)),
                        "the quoted lines have changed"
                    );
                }
                Ok((quote, source))
            })?
            .context("background workers are busy")?;
        Ok(SourceTask(task))
    }
}

impl Workspace {
    fn locate_source(
        &self,
        source: &SourceRevision,
        live_document: bool,
        cancellation: &Cancellation,
    ) -> Result<SourceLocation> {
        cancellation.check()?;
        let relative = source.path();
        let path = self.filesystem.workspace_path(&self.root, relative)?;
        let name = relative.to_str().context("expected a UTF-8 source path")?;
        match source {
            SourceRevision::Document { .. } if live_document => {
                ensure!(
                    self.filesystem.canonicalize(&path)? == path,
                    "document path changed"
                );
                Ok(SourceLocation::Live(path))
            }
            SourceRevision::Document { .. } | SourceRevision::Worktree { .. } => {
                let ComparisonFile::Text(contents) =
                    self.read_comparison_file(&path, cancellation)?
                else {
                    bail!("source is missing or no longer text");
                };
                Ok(SourceLocation::File { path, contents })
            }
            SourceRevision::Index { representation, .. } => {
                let (blob, text) = match representation {
                    IndexRepresentation::Blob => {
                        let blob = self
                            .repository()?
                            .index_blob(name, cancellation)?
                            .context("file is no longer in the index")?;
                        let ComparisonContent::Text(text) = blob.content else {
                            bail!("index source is no longer text");
                        };
                        (blob.oid, text)
                    }
                    IndexRepresentation::Worktree => {
                        let (IndexDocument::Present(content) | IndexDocument::Deleted(content)) =
                            self.read_index_document(&path, cancellation)?;
                        let ComparisonContent::Text(snapshot) = content else {
                            bail!("index source is no longer text");
                        };
                        let blob = snapshot
                            .index
                            .blob_oid()
                            .context("file is no longer in the index")?;
                        (blob.to_owned(), snapshot.text)
                    }
                };
                Ok(SourceLocation::Snapshot(FileSnapshot {
                    id: SnapshotId::index(
                        self.root.to_string_lossy().into_owned(),
                        name.to_owned(),
                        blob,
                        *representation,
                    ),
                    text,
                }))
            }
            SourceRevision::Head { .. } | SourceRevision::Commit { .. } => {
                let commit = if let SourceRevision::Commit { commit, .. } = source {
                    commit.clone()
                } else {
                    self.repository()?
                        .head_oid(cancellation)?
                        .context("HEAD is missing")?
                };
                let QueryResult::Snapshot { snapshot } =
                    self.read_historical_snapshot(&commit, name, cancellation)?
                else {
                    bail!("source unavailable at this revision");
                };
                Ok(SourceLocation::Snapshot(snapshot))
            }
        }
    }
}
