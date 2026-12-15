use super::*;
use zess_git::{
    ComparisonContent, DiffSide, DiffTarget, IndexSnapshot, LineChange, StagedDiff,
    patch::{LineKind, RawPatch},
};
use zess_protocol::resource::{
    GitComparison, GitComparisonDocument, GitComparisonOutcome, GitComparisonUnavailable,
    StagedHunk,
};
use zess_services::{ComparisonFile, IndexDocument, QueryRequest, QueryResult};

pub(super) enum PageEffect {
    Request(HostRequest),
    Document(PageDocument),
}

enum WorktreeSourceOutcome {
    Reading {
        task: QueryTask,
        read: WorktreeRead,
    },
    Document {
        buffer_id: BufferId,
        baseline: IndexSnapshot,
    },
    Deleted(ComparisonContent<IndexSnapshot>),
    Binary,
}

fn staged_hunks(raw: &str) -> Result<Vec<StagedHunk>> {
    let patch = RawPatch::parse(raw)?;
    let mut changes = Vec::new();
    for hunk in patch.hunks() {
        let has_original_lines = hunk
            .lines
            .iter()
            .any(|line| matches!(line.kind, LineKind::Deletion | LineKind::Context));
        let has_staged_lines = hunk
            .lines
            .iter()
            .any(|line| matches!(line.kind, LineKind::Addition | LineKind::Context));
        let mut original_line = hunk.old_start - usize::from(has_original_lines);
        let mut staged_line = hunk.new_start - usize::from(has_staged_lines);
        for block in hunk.lines.split(|line| line.kind == LineKind::Context) {
            let first = block
                .iter()
                .find(|line| matches!(line.kind, LineKind::Addition | LineKind::Deletion));
            if let (Some(first), Some(end)) = (first, block.last()) {
                let original_start = original_line;
                let staged_start = staged_line;
                for line in block {
                    original_line += usize::from(line.kind == LineKind::Deletion);
                    staged_line += usize::from(line.kind == LineKind::Addition);
                }
                changes.push(StagedHunk {
                    change: LineChange {
                        original: original_start..original_line,
                        modified: staged_start..staged_line,
                    },
                    rows: first.row..=end.row,
                });
            }
            original_line += 1;
            staged_line += 1;
        }
    }
    Ok(changes)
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

    fn start_worktree_source(
        &self,
        path: &str,
        source: WorktreeSource,
        generation: u64,
        line: usize,
    ) -> Result<PendingSource> {
        use std::path::Component;

        let path = Path::new(path);
        anyhow::ensure!(
            path.components()
                .all(|part| matches!(part, Component::Normal(_) | Component::CurDir)),
            "path must remain relative to the workspace"
        );
        let path = self.workspace.join(path);
        let task = self
            .services
            .borrow_mut()
            .start_query(QueryRequest::IndexDocument { path: path.clone() })?;
        Ok(PendingSource {
            task,
            generation,
            line,
            target: PendingSourceTarget::Worktree {
                path,
                source,
                read: WorktreeRead::Index,
            },
        })
    }

    pub(super) fn start_page_live_diff(
        &self,
        path: &str,
        line: usize,
        generation: u64,
    ) -> Result<PendingSource> {
        self.start_worktree_source(path, WorktreeSource::LiveDiff, generation, line)
    }

    pub(super) fn start_git_comparison(
        &self,
        side: DiffSide,
        target: DiffTarget,
        generation: u64,
        request: ComparisonRequest,
    ) -> Result<PendingSource> {
        if side == DiffSide::Unstaged {
            let path = target.path.clone();
            return self.start_worktree_source(
                &path,
                WorktreeSource::GitComparison { target, request },
                generation,
                0,
            );
        }
        let task = self
            .services
            .borrow_mut()
            .start_query(QueryRequest::StagedDocument {
                target: target.clone(),
            })?;
        Ok(PendingSource {
            task,
            generation,
            line: 0,
            target: PendingSourceTarget::StagedComparison { target, request },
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
            hunks = staged_hunks(&raw)?;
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
    ) -> ComparisonContent<GitComparisonDocument> {
        let ComparisonContent::Text(baseline) = baseline else {
            return ComparisonContent::Binary;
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
        ComparisonContent::Text(GitComparisonDocument {
            buffer_id,
            comparison: GitComparison::UnstagedDeletion { target, baseline },
        })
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
            HostRequest::OpenFile { path, line }
            | HostRequest::OpenBrowserSource { path, line } => {
                (self.load_plugin_file(&path)?, line, false)
            }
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
                output.requests.push(HostRequest::Error {
                    error: zess_error::ErrorReport::capture(&error),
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
        request: ComparisonRequest,
        result: Result<ComparisonContent<GitComparisonDocument>>,
    ) {
        let outcome = match result {
            Ok(ComparisonContent::Text(document)) => GitComparisonOutcome::Document(document),
            Ok(ComparisonContent::Binary) => {
                GitComparisonOutcome::Unavailable(GitComparisonUnavailable::Binary)
            }
            Err(error) => GitComparisonOutcome::Unavailable(GitComparisonUnavailable::Failed {
                error: zess_error::ErrorReport::capture(&error),
            }),
        };
        let kind = match request {
            ComparisonRequest::Navigation => ResourceUpdateKind::GitComparison(outcome),
            ComparisonRequest::Symbol(symbol) => {
                let Some(outcome) =
                    self.validate_symbol_navigation(id, generation, symbol, outcome)
                else {
                    return;
                };
                ResourceUpdateKind::GitComparison(outcome)
            }
            ComparisonRequest::Project { request_id } => ResourceUpdateKind::ProjectComparison {
                request_id,
                outcome,
            },
        };
        self.publish_git_comparison_outcome(id, generation, kind);
    }

    pub(super) fn publish_git_comparison_outcome(
        &mut self,
        id: u64,
        generation: u64,
        kind: ResourceUpdateKind,
    ) {
        self.client_state
            .resources
            .updates
            .push(ResourcePublication::ordered(ResourceUpdate {
                cache: zess_protocol::resource::ResourceCacheUpdate::default(),
                kind,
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

    fn worktree_source_outcome(
        &mut self,
        path: &Path,
        read: WorktreeRead,
        result: Result<QueryResult>,
    ) -> Result<WorktreeSourceOutcome> {
        match read {
            WorktreeRead::Index => match result? {
                QueryResult::IndexDocument(IndexDocument::Present(ComparisonContent::Text(
                    baseline,
                ))) => {
                    if let Some(buffer_id) = self.workspace_document_at(path) {
                        return Ok(WorktreeSourceOutcome::Document {
                            buffer_id,
                            baseline,
                        });
                    }

                    let mut services = self.services.borrow_mut();
                    let watch = FileWatch::new(path, &mut services)?;
                    let task = services.start_query(QueryRequest::ReadComparisonFile {
                        path: path.to_owned(),
                    })?;
                    Ok(WorktreeSourceOutcome::Reading {
                        task,
                        read: WorktreeRead::File { baseline, watch },
                    })
                }
                QueryResult::IndexDocument(IndexDocument::Present(ComparisonContent::Binary)) => {
                    Ok(WorktreeSourceOutcome::Binary)
                }
                QueryResult::IndexDocument(IndexDocument::Deleted(baseline)) => {
                    Ok(WorktreeSourceOutcome::Deleted(baseline))
                }
                _ => bail!("Git index query returned another kind of result"),
            },
            WorktreeRead::File { baseline, watch } => {
                // An ordinary open or another comparison may have published the document
                // while the file was being read. Its current contents are authoritative.
                if let Some(buffer_id) = self.workspace_document_at(path) {
                    return Ok(WorktreeSourceOutcome::Document {
                        buffer_id,
                        baseline,
                    });
                }

                match result? {
                    QueryResult::ComparisonFile(ComparisonFile::Text(rope)) => {
                        let text = TextBuffer::from_saved_file(
                            path,
                            path.to_owned(),
                            rope,
                            self.services.borrow().file_system(),
                            self.syntax_provider.clone(),
                        );
                        let buffer_id = self.register_file_buffer(text, watch);
                        Ok(WorktreeSourceOutcome::Document {
                            buffer_id,
                            baseline,
                        })
                    }
                    QueryResult::ComparisonFile(ComparisonFile::Missing) => {
                        let task = self.services.borrow_mut().start_query(
                            QueryRequest::IndexDocument {
                                path: path.to_owned(),
                            },
                        )?;
                        Ok(WorktreeSourceOutcome::Reading {
                            task,
                            read: WorktreeRead::Index,
                        })
                    }
                    QueryResult::ComparisonFile(ComparisonFile::Binary) => {
                        Ok(WorktreeSourceOutcome::Binary)
                    }
                    _ => bail!("worktree read returned another kind of result"),
                }
            }
        }
    }

    fn publish_worktree_source(
        &mut self,
        id: u64,
        generation: u64,
        line: usize,
        source: WorktreeSource,
        result: Result<WorktreeSourceOutcome>,
    ) {
        if matches!(result, Ok(WorktreeSourceOutcome::Document { .. })) {
            self.client_state.resources.workspace_changed = true;
        }
        match source {
            WorktreeSource::LiveDiff => {
                let document = result.and_then(|outcome| match outcome {
                    WorktreeSourceOutcome::Document {
                        buffer_id,
                        baseline,
                    } => Ok(PageDocument {
                        buffer_id,
                        line,
                        fullscreen: false,
                        live_diff: Some(baseline),
                    }),
                    WorktreeSourceOutcome::Deleted(_) => bail!("Git source file no longer exists"),
                    WorktreeSourceOutcome::Binary => bail!("Git comparison file is binary"),
                    WorktreeSourceOutcome::Reading { .. } => unreachable!(),
                });
                self.publish_source_navigation(id, generation, document);
            }
            WorktreeSource::GitComparison { target, request } => {
                let comparison = result.and_then(|outcome| match outcome {
                    WorktreeSourceOutcome::Document {
                        buffer_id,
                        baseline,
                    } => Ok(ComparisonContent::Text(GitComparisonDocument {
                        buffer_id,
                        comparison: GitComparison::Unstaged { target, baseline },
                    })),
                    WorktreeSourceOutcome::Deleted(baseline) => {
                        Ok(self.deleted_worktree_comparison(target, baseline))
                    }
                    WorktreeSourceOutcome::Binary => Ok(ComparisonContent::Binary),
                    WorktreeSourceOutcome::Reading { .. } => unreachable!(),
                });
                self.publish_git_comparison(id, generation, request, comparison);
            }
        }
    }

    pub(super) fn poll_page_sources(&mut self) {
        let mut completed = Vec::new();
        {
            let mut services = self.services.borrow_mut();
            for (&id, page) in &mut self.client_state.resources.active {
                let comparisons = &mut page.project_comparisons;
                for index in (0..comparisons.len()).rev() {
                    if let Some(result) = comparisons[index].poll(&mut services) {
                        completed.push((id, comparisons.swap_remove(index), result));
                    }
                }
                let Some(SourceNavigation::Reading(pending)) = &mut page.source_navigation else {
                    continue;
                };
                let Some(result) = pending.poll(&mut services) else {
                    continue;
                };
                let Some(SourceNavigation::Reading(pending)) = page.source_navigation.take() else {
                    unreachable!("the source read was just polled");
                };
                completed.push((id, pending, result));
            }
        }
        for (id, pending, result) in completed {
            let PendingSource {
                target,
                generation,
                line,
                ..
            } = pending;
            match target {
                PendingSourceTarget::Worktree { path, source, read } => {
                    match self.worktree_source_outcome(&path, read, result) {
                        Ok(WorktreeSourceOutcome::Reading { task, read }) => {
                            self.client_state
                                .resources
                                .active
                                .get_mut(&id)
                                .unwrap()
                                .queue_source_read(PendingSource {
                                    task,
                                    generation,
                                    line,
                                    target: PendingSourceTarget::Worktree { path, source, read },
                                });
                        }
                        result => {
                            self.publish_worktree_source(id, generation, line, source, result);
                        }
                    }
                }
                PendingSourceTarget::StagedComparison { target, request } => {
                    let comparison = result.and_then(|result| match result {
                        QueryResult::StagedDocument(ComparisonContent::Text(snapshot)) => self
                            .staged_comparison(id, target, snapshot)
                            .map(ComparisonContent::Text),
                        QueryResult::StagedDocument(ComparisonContent::Binary) => {
                            Ok(ComparisonContent::Binary)
                        }
                        _ => bail!("Git comparison query returned another kind of result"),
                    });
                    self.publish_git_comparison(id, generation, request, comparison);
                }
                PendingSourceTarget::Commit { fullscreen } => {
                    let document = result.and_then(|result| match result {
                        QueryResult::Snapshot { snapshot } => {
                            let presentation = if fullscreen {
                                SnapshotPresentation::Fullscreen
                            } else {
                                SnapshotPresentation::Editor
                            };
                            let buffer = self.snapshot_buffer(snapshot, presentation);
                            Ok(self.resource_document(buffer, line, fullscreen))
                        }
                        QueryResult::Unsupported { message } => Err(anyhow::Error::msg(message)),
                        _ => bail!("Git source query returned another kind of result"),
                    });
                    self.publish_source_navigation(id, generation, document);
                }
            }
        }
    }
}
