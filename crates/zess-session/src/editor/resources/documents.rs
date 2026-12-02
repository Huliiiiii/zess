use super::*;
use zess_git::{
    ComparisonContent, DiffSide, DiffTarget, StagedDiff,
    patch::{LineKind, RawPatch},
};
use zess_protocol::resource::{
    GitComparison, GitComparisonDocument, GitComparisonOutcome, GitComparisonUnavailable,
    StagedHunk,
};
use zess_services::{IndexDocument, QueryResult};

pub(super) enum PageEffect {
    Request(HostRequest),
    Document(PageDocument),
}

fn staged_hunks(raw: &str, staged: &str) -> Result<Vec<StagedHunk>> {
    let patch = RawPatch::parse(raw)?;
    let last = staged.bytes().filter(|&byte| byte == b'\n').count();
    Ok(patch
        .hunks()
        .filter_map(|hunk| {
            let has_staged_lines = hunk
                .lines
                .iter()
                .any(|line| matches!(line.kind, LineKind::Addition | LineKind::Context));
            let mut staged_line = hunk.new_start - usize::from(has_staged_lines);
            let mut changes = None;
            for line in &hunk.lines {
                if matches!(line.kind, LineKind::Addition | LineKind::Deletion) {
                    let at = staged_line.min(last);
                    let (first, end) = changes.get_or_insert((at, at));
                    *first = (*first).min(at);
                    *end = at;
                }
                if matches!(line.kind, LineKind::Addition | LineKind::Context) {
                    staged_line += 1;
                }
            }
            let (first, end) = changes?;
            Some(StagedHunk {
                lines: first..=end,
                rows: hunk.rows(),
            })
        })
        .collect())
}

impl Session {
    fn resource_document(
        &mut self,
        buffer_id: BufferId,
        line: usize,
        fullscreen: bool,
    ) -> PageDocument {
        self.client_state.resources.workspace_changed = true;
        if fullscreen {
            self.client_state
                .resources
                .fullscreen_documents
                .insert(buffer_id);
        } else if !self
            .projected_client_workspace()
            .buffers
            .contains(&buffer_id)
        {
            let id = self.id();
            self.client_state
                .client_actions
                .push(zess_protocol::ClientAction {
                    id,
                    kind: zess_protocol::ClientActionKind::Open { buffer_id },
                });
        }
        PageDocument {
            buffer_id,
            line,
            fullscreen,
            live_diff: None,
        }
    }

    pub(super) fn start_page_live_diff(
        &self,
        path: &str,
        line: usize,
        generation: u64,
    ) -> Result<PendingSource> {
        let path = self
            .services
            .borrow()
            .file_system()
            .workspace_path(&self.workspace, Path::new(path))?;
        let handle = self
            .services
            .borrow_mut()
            .start_query(zess_services::QueryRequest::IndexDocument { path: path.clone() })?;
        Ok(PendingSource {
            handle,
            generation,
            line,
            target: PendingSourceTarget::LiveDiff { path },
        })
    }

    pub(super) fn start_git_comparison(
        &self,
        side: DiffSide,
        target: DiffTarget,
        generation: u64,
    ) -> Result<PendingSource> {
        use zess_services::QueryRequest;

        let (worktree, request) = match side {
            DiffSide::Unstaged => {
                let path = self
                    .services
                    .borrow()
                    .file_system()
                    .workspace_path(&self.workspace, Path::new(&target.path))?;
                (Some(path.clone()), QueryRequest::IndexDocument { path })
            }
            DiffSide::Staged => (
                None,
                QueryRequest::StagedDocument {
                    target: target.clone(),
                },
            ),
        };
        let handle = self.services.borrow_mut().start_query(request)?;
        Ok(PendingSource {
            handle,
            generation,
            line: 0,
            target: PendingSourceTarget::GitComparison { target, worktree },
        })
    }

    pub(super) fn comparison_snapshot(&mut self, snapshot: FileSnapshot) -> BufferId {
        let buffer = self.add_snapshot_buffer(snapshot);
        self.client_state
            .resources
            .comparison_documents
            .insert(buffer);
        self.client_state.resources.workspace_changed = true;
        buffer
    }

    fn staged_comparison(
        &mut self,
        subscription: u64,
        target: DiffTarget,
        snapshot: StagedDiff,
    ) -> Result<GitComparisonDocument> {
        let mut hunks = Vec::new();
        let mut patch_revision = None;
        if let Some(raw) = snapshot.patch {
            hunks = staged_hunks(&raw, &snapshot.staged)?;
            if !hunks.is_empty() {
                let page = self
                    .client_state
                    .resources
                    .active
                    .get_mut(&subscription)
                    .unwrap();
                patch_revision = Some(page.patches.publish_staged_comparison(target.clone(), raw));
            }
        }
        let index = FileSnapshot {
            id: zess_plugin::SnapshotId {
                repository: self.workspace.to_string_lossy().into_owned(),
                commit: "index".into(),
                path: target.path.clone(),
                blob: snapshot.staged_oid,
            },
            text: snapshot.staged,
        };
        let buffer_id = self.comparison_snapshot(index);
        Ok(GitComparisonDocument {
            buffer_id,
            comparison: GitComparison::Staged {
                target,
                baseline: snapshot.original,
                patch_revision,
                hunks,
            },
        })
    }

    pub(super) fn deleted_worktree_comparison(
        &mut self,
        target: DiffTarget,
        baseline: ComparisonContent<zess_git::IndexSnapshot>,
    ) -> Result<ComparisonContent<GitComparisonDocument>> {
        let ComparisonContent::Text(baseline) = baseline else {
            return Ok(ComparisonContent::Binary);
        };
        let buffer_id = self.comparison_snapshot(FileSnapshot {
            id: zess_plugin::SnapshotId {
                repository: self.workspace.to_string_lossy().into_owned(),
                commit: "deleted-worktree".into(),
                path: target.path.clone(),
                blob: String::new(),
            },
            text: String::new(),
        });
        Ok(ComparisonContent::Text(GitComparisonDocument {
            buffer_id,
            comparison: GitComparison::UnstagedDeletion { target, baseline },
        }))
    }

    pub(super) fn open_page_worktree_source(
        &mut self,
        path: &str,
        line: usize,
        presentation: SnapshotPresentation,
    ) -> Result<PageDocument> {
        let path = self.plugin_file_path(path)?;
        anyhow::ensure!(
            self.services.borrow().file_system().try_exists(&path)?,
            "Git source file no longer exists"
        );
        let (buffer, fullscreen) = match presentation {
            SnapshotPresentation::Fullscreen => (self.open_file_buffer(&path)?, true),
            SnapshotPresentation::Editor => (self.load_file(&path)?, false),
        };
        Ok(self.resource_document(buffer, line, fullscreen))
    }

    pub(super) fn page_document_request(&mut self, request: HostRequest) -> Result<PageEffect> {
        let (buffer, line, fullscreen) = match request {
            HostRequest::FocusText { buffer_id, line } => {
                anyhow::ensure!(
                    matches!(
                        self.buffers.get(&buffer_id),
                        Some(Buffer::Text(_) | Buffer::Snapshot { .. })
                    ),
                    "source text buffer no longer exists"
                );
                (
                    buffer_id,
                    line,
                    self.client_state
                        .resources
                        .fullscreen_documents
                        .contains(&buffer_id),
                )
            }
            HostRequest::OpenFile { path, line } => (self.load_plugin_file(&path)?, line, false),
            HostRequest::FileLayer { path, line } => {
                let path = self.plugin_file_path(&path)?;
                (self.open_file_buffer(&path)?, line, true)
            }
            HostRequest::OpenWorktreeSource {
                path,
                line,
                presentation,
            } => {
                return self
                    .open_page_worktree_source(&path, line, presentation)
                    .map(PageEffect::Document);
            }
            HostRequest::OpenSnapshot {
                snapshot,
                presentation,
            } => (
                self.snapshot_buffer(snapshot, presentation),
                0,
                matches!(presentation, SnapshotPresentation::Fullscreen),
            ),
            HostRequest::Action { name, argument } if name == "browser.open-source" => {
                let path = argument["path"]
                    .as_str()
                    .context("browser.open-source requires a path")?;
                let line = argument["line"].as_u64().unwrap_or(0) as usize;
                (self.load_plugin_file(path)?, line, false)
            }
            request => return Ok(PageEffect::Request(request)),
        };
        Ok(PageEffect::Document(
            self.resource_document(buffer, line, fullscreen),
        ))
    }

    pub(super) fn release_comparison_document(&mut self, id: BufferId) -> bool {
        if !self.client_state.resources.comparison_documents.remove(&id) {
            return false;
        }
        self.buffers.remove(&id);
        self.client_state.resources.workspace_changed = true;
        true
    }

    pub(crate) fn close_page_document(&mut self, id: BufferId, force: bool) -> Result<()> {
        if self.release_comparison_document(id) || !self.buffers.contains_key(&id) {
            return Ok(());
        }
        anyhow::ensure!(
            self.client_state
                .resources
                .fullscreen_documents
                .contains(&id),
            "buffer is not a fullscreen document"
        );
        anyhow::ensure!(
            force || !matches!(self.buffers.get(&id), Some(Buffer::Text(text)) if text.modified()),
            "unsaved buffer; :w or :q!"
        );
        self.client_state.resources.workspace_changed = true;
        self.client_state.resources.fullscreen_documents.remove(&id);
        self.remove_file_watch(id);
        self.buffers.remove(&id);
        Ok(())
    }

    pub(super) fn publish_source_navigation(
        &mut self,
        id: u64,
        generation: u64,
        result: Result<PageDocument>,
    ) {
        let mut output = PluginOutput::default();
        let document = match result {
            Ok(document) => Some(document),
            Err(error) => {
                output.requests.push(HostRequest::Message {
                    text: format!("{error:#}"),
                });
                None
            }
        };
        self.client_state
            .resources
            .updates
            .push(ResourcePublication::ordered(ResourceUpdate {
                cache: zess_protocol::resource::ResourceCacheUpdate::default(),
                kind: ResourceUpdateKind::SourceNavigation,
                subscription_id: id,
                generation,
                document_scoped: self.client_state.resources.active[&id]
                    .text_source
                    .is_some(),
                document,
                patch_revision: None,
                metadata: None,
                output,
            }));
    }

    pub(super) fn publish_git_comparison(
        &mut self,
        id: u64,
        generation: u64,
        result: Result<ComparisonContent<GitComparisonDocument>>,
    ) {
        let outcome = match result {
            Ok(ComparisonContent::Text(document)) => GitComparisonOutcome::Document(document),
            Ok(ComparisonContent::Binary) => {
                GitComparisonOutcome::Unavailable(GitComparisonUnavailable::Binary)
            }
            Err(error) => GitComparisonOutcome::Unavailable(GitComparisonUnavailable::Failed {
                message: format!("{error:#}"),
            }),
        };
        self.client_state
            .resources
            .updates
            .push(ResourcePublication::ordered(ResourceUpdate {
                cache: zess_protocol::resource::ResourceCacheUpdate::default(),
                kind: ResourceUpdateKind::GitComparison(outcome),
                subscription_id: id,
                generation,
                document_scoped: self.client_state.resources.active[&id]
                    .text_source
                    .is_some(),
                document: None,
                patch_revision: None,
                metadata: None,
                output: PluginOutput::default(),
            }));
    }

    fn git_comparison_document(
        &mut self,
        subscription: u64,
        target: DiffTarget,
        worktree: Option<PathBuf>,
        result: QueryResult,
    ) -> Result<ComparisonContent<GitComparisonDocument>> {
        match (result, worktree) {
            (
                QueryResult::IndexDocument(IndexDocument::Present(ComparisonContent::Text(
                    baseline,
                ))),
                Some(path),
            ) => {
                let ComparisonContent::Text(buffer_id) = self.load_comparison_file(&path)? else {
                    return Ok(ComparisonContent::Binary);
                };
                self.client_state.resources.workspace_changed = true;
                Ok(ComparisonContent::Text(GitComparisonDocument {
                    buffer_id,
                    comparison: GitComparison::Unstaged { target, baseline },
                }))
            }
            (QueryResult::StagedDocument(ComparisonContent::Text(snapshot)), None) => self
                .staged_comparison(subscription, target, snapshot)
                .map(ComparisonContent::Text),
            (QueryResult::IndexDocument(IndexDocument::Deleted(baseline)), Some(_)) => {
                self.deleted_worktree_comparison(target, baseline)
            }
            (
                QueryResult::IndexDocument(IndexDocument::Present(ComparisonContent::Binary)),
                Some(_),
            )
            | (QueryResult::StagedDocument(ComparisonContent::Binary), None) => {
                Ok(ComparisonContent::Binary)
            }
            _ => bail!("Git comparison query returned another kind of result"),
        }
    }

    pub(super) fn poll_page_sources(&mut self) {
        let mut completed = Vec::new();
        {
            let mut services = self.services.borrow_mut();
            for (&id, page) in &mut self.client_state.resources.active {
                let Some(pending) = &page.pending_source else {
                    continue;
                };
                let result = match services.poll_query(pending.handle) {
                    Ok(zess_services::QueryPoll::Pending) => continue,
                    Ok(zess_services::QueryPoll::Ready(result)) => {
                        result.map_err(anyhow::Error::msg)
                    }
                    Err(error) => Err(error),
                };
                completed.push((id, page.pending_source.take().unwrap(), result));
            }
        }
        for (id, pending, result) in completed {
            if let PendingSourceTarget::GitComparison { target, worktree } = pending.target {
                let comparison = result
                    .and_then(|result| self.git_comparison_document(id, target, worktree, result));
                self.publish_git_comparison(id, pending.generation, comparison);
                continue;
            }
            let document = result.and_then(|result| match (result, pending.target) {
                (
                    QueryResult::IndexDocument(IndexDocument::Present(snapshot)),
                    PendingSourceTarget::LiveDiff { path },
                ) => {
                    let ComparisonContent::Text(snapshot) = snapshot else {
                        bail!("Git index file is binary");
                    };
                    let buffer_id = self.load_file(&path)?;
                    self.client_state.resources.workspace_changed = true;
                    Ok(PageDocument {
                        buffer_id,
                        line: pending.line,
                        fullscreen: false,
                        live_diff: Some(snapshot),
                    })
                }
                (
                    zess_services::QueryResult::Snapshot { snapshot },
                    PendingSourceTarget::Commit { fullscreen },
                ) => {
                    let presentation = if fullscreen {
                        SnapshotPresentation::Fullscreen
                    } else {
                        SnapshotPresentation::Editor
                    };
                    let buffer = self.snapshot_buffer(snapshot, presentation);
                    Ok(self.resource_document(buffer, pending.line, fullscreen))
                }
                (zess_services::QueryResult::Unsupported { message }, _) => {
                    Err(anyhow::Error::msg(message))
                }
                _ => bail!("Git source query returned another kind of result"),
            });
            self.publish_source_navigation(id, pending.generation, document);
        }
    }
}
