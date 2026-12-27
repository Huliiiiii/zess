use std::{path::PathBuf, sync::mpsc::TryRecvError};

use anyhow::{Context, Result, bail, ensure};
use helix_core::Rope;
use zess_git::ComparisonContent;
use zess_plugin::{
    FileSnapshot, SnapshotId,
    review::{IndexRepresentation, ReviewQuote, ReviewSource},
};

use crate::{
    Cancellation, ComparisonFile, IndexDocument, Job, JobScheduler, NativeServices, QueryResult,
    Workspace,
};

pub enum ReviewLocation {
    Live(PathBuf),
    File { path: PathBuf, contents: Rope },
    Snapshot(FileSnapshot),
}

pub struct ReviewSourceTask(Job<Result<ReviewLocation>>);

impl ReviewSourceTask {
    pub fn poll(&self) -> Result<Option<ReviewLocation>> {
        match self.0.result.try_recv() {
            Ok(result) => result.map(Some),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => bail!("review source worker stopped"),
        }
    }
}

impl Drop for ReviewSourceTask {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl NativeServices {
    pub fn start_review_source(
        &mut self,
        quote: ReviewQuote,
        live_document: bool,
    ) -> Result<ReviewSourceTask> {
        quote.validate()?;
        if self.scheduler.is_none() {
            self.scheduler = Some(JobScheduler::new(&self.workspace)?);
        }
        let task = self
            .scheduler
            .as_ref()
            .unwrap()
            .start_task(move |workspace, cancellation| {
                let source = workspace.review_source(&quote.source, live_document, cancellation)?;
                if let ReviewLocation::Snapshot(snapshot) = &source {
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
                Ok(source)
            })?
            .context("background workers are busy")?;
        Ok(ReviewSourceTask(task))
    }
}

impl Workspace {
    fn review_source(
        &self,
        source: &ReviewSource,
        live_document: bool,
        cancellation: &Cancellation,
    ) -> Result<ReviewLocation> {
        cancellation.check()?;
        let relative = source.path();
        let path = self.filesystem.workspace_path(&self.root, relative)?;
        let name = relative.to_str().context("expected a UTF-8 review path")?;
        match source {
            ReviewSource::Document { .. } if live_document => {
                ensure!(
                    self.filesystem.canonicalize(&path)? == path,
                    "review document path changed"
                );
                Ok(ReviewLocation::Live(path))
            }
            ReviewSource::Document { .. } | ReviewSource::Worktree { .. } => {
                let ComparisonFile::Text(contents) =
                    self.read_comparison_file(&path, cancellation)?
                else {
                    bail!("review source is missing or no longer text");
                };
                Ok(ReviewLocation::File { path, contents })
            }
            ReviewSource::Index { representation, .. } => {
                let (blob, text) = match representation {
                    IndexRepresentation::Blob => {
                        let blob = self
                            .repository()?
                            .index_blob(name, cancellation)?
                            .context("review file is no longer in the index")?;
                        let ComparisonContent::Text(text) = blob.content else {
                            bail!("review index source is no longer text");
                        };
                        (blob.oid, text)
                    }
                    IndexRepresentation::Worktree => {
                        let (IndexDocument::Present(content) | IndexDocument::Deleted(content)) =
                            self.read_index_document(&path, cancellation)?;
                        let ComparisonContent::Text(snapshot) = content else {
                            bail!("review index source is no longer text");
                        };
                        let blob = snapshot
                            .index
                            .blob_oid()
                            .context("review file is no longer in the index")?;
                        (blob.to_owned(), snapshot.text)
                    }
                };
                Ok(ReviewLocation::Snapshot(FileSnapshot {
                    id: SnapshotId::index(
                        self.root.to_string_lossy().into_owned(),
                        name.to_owned(),
                        blob,
                        *representation,
                    ),
                    text,
                }))
            }
            ReviewSource::Head { .. } | ReviewSource::Commit { .. } => {
                let commit = if let ReviewSource::Commit { commit, .. } = source {
                    commit.clone()
                } else {
                    self.repository()?
                        .head_oid(cancellation)?
                        .context("HEAD is missing")?
                };
                let QueryResult::Snapshot { snapshot } =
                    self.read_historical_snapshot(&commit, name, cancellation)?
                else {
                    bail!("review source unavailable at this revision");
                };
                Ok(ReviewLocation::Snapshot(snapshot))
            }
        }
    }
}
