use super::*;
use zess_protocol::workspace_view::{DiffFocus, LayerContent};
use zess_text::TrackedJump;

#[derive(PartialEq)]
pub(in crate::workbench) struct GitJump {
    side: DiffSide,
    target: DiffTarget,
    comparison: Comparison,
    point: GitPoint,
}

#[derive(PartialEq)]
enum Comparison {
    Project {
        combined: bool,
        viewport: project::ProjectViewport,
    },
    File {
        buffer: u64,
        viewport: FileViewport,
    },
}

#[derive(PartialEq)]
pub(super) struct GitPoint {
    focus: DiffFocus,
    on_fold_marker: bool,
    jump: TrackedJump,
}

impl GitPoint {
    fn capture(editor: &mut DiffEditor, documents: &mut Documents) -> Option<Self> {
        let focus = editor.focus();
        let on_fold_marker = editor.cursor_on_fold_marker(documents);
        let (text, view) = if let Some(text) = editor.active_baseline_mut() {
            (text, BASELINE_VIEW)
        } else {
            let DocumentPane { buffer_id, view_id } = editor.pane;
            documents.position(buffer_id, view_id)?;
            (documents.text_mut(buffer_id)?, view_id)
        };
        Some(Self {
            focus,
            on_fold_marker,
            jump: text.track_jump(view),
        })
    }

    const fn source(&self) -> SectionSource {
        if self.focus.is_baseline() {
            SectionSource::Baseline
        } else {
            SectionSource::Current
        }
    }

    pub(super) fn restore_section(&self, editor: &mut DiffEditor, documents: &mut Documents) {
        self.restore(editor, documents);
        if self.on_fold_marker {
            editor.keep_section_cursor_on_fold(documents);
        } else {
            editor.reveal_section_cursor(documents);
        }
    }

    fn restore(&self, editor: &mut DiffEditor, documents: &mut Documents) {
        editor.restore_jump(documents, self.focus, &self.jump);
    }
}

impl Workbench {
    pub(in crate::workbench) fn reveal_git_jump_destination(&mut self, pane: DocumentPane) {
        let Some(editor) = self
            .git
            .as_mut()
            .and_then(|git| git.active_editor_mut(pane))
        else {
            return;
        };
        if let Some(text) = editor.active_baseline_mut() {
            text.reveal_jump(BASELINE_VIEW);
        } else if let Some(text) = self.documents.text_for_view(editor.pane) {
            text.reveal_jump(editor.pane.view_id);
        }
    }

    pub(in crate::workbench) fn git_jump_location(
        &mut self,
        pane: DocumentPane,
    ) -> Option<GitJump> {
        let project = self.project_diff_pane(pane.view_id);
        let git = self.git.as_mut()?;
        let comparison = if project {
            let project = git.project()?;
            Comparison::Project {
                combined: project.active_combined(),
                viewport: project.jump_viewport(&mut self.documents)?,
            }
        } else {
            Comparison::File {
                buffer: pane.buffer_id,
                viewport: git.comparison.as_ref()?.file_viewport(&mut self.documents),
            }
        };
        let editor = git.active_editor_mut(pane)?;
        let point = GitPoint::capture(editor, &mut self.documents)?;
        let (side, target) = editor.target();
        Some(GitJump {
            side,
            target: target.clone(),
            comparison,
            point,
        })
    }

    pub(in crate::workbench) fn restore_git_jump(
        &mut self,
        layer: u64,
        location: &GitJump,
        state: &SessionSnapshot,
    ) -> Result<JumpRestore> {
        let Some(view) = self.stack_layer_view(layer) else {
            return Ok(JumpRestore::Unavailable);
        };
        let GitJump {
            side,
            target,
            comparison,
            point,
        } = location;
        match *comparison {
            Comparison::Project {
                combined,
                ref viewport,
            } => {
                let Some(file) = self
                    .git
                    .as_ref()
                    .and_then(|git| git.projects.get(&Some(layer)))
                    .and_then(|project| {
                        project.jump_file(*side, target, combined, point.source(), &self.documents)
                    })
                else {
                    return Ok(JumpRestore::Unavailable);
                };
                self.reveal_stack_layer(layer)?;
                let project = self
                    .git
                    .as_mut()
                    .unwrap()
                    .projects
                    .get_mut(&Some(layer))
                    .unwrap();
                project.restore_jump(file, *side, combined, point, viewport, &mut self.documents);
                self.sync_git_project_sidebar();
                self.activate_git_project();
            }
            Comparison::File {
                buffer,
                ref viewport,
            } => {
                let pane = DocumentPane {
                    view_id: view,
                    buffer_id: buffer,
                };
                if self.git.as_ref().is_none_or(|git| git.comparison.is_none()) {
                    if *side != DiffSide::Unstaged
                        || !self.can_reopen_comparison(layer, buffer, target, state)
                        || self.git.as_ref().is_some_and(|git| {
                            !matches!(git.query, ComparisonQuery::Idle)
                                && git.query.jump_layer() != Some(layer)
                        })
                    {
                        return Ok(JumpRestore::Unavailable);
                    }
                    if !self.reopen_git_comparison(layer, pane, target, viewport.layout)? {
                        return Ok(JumpRestore::Waiting);
                    }
                }
                let editor = self.git.as_ref().unwrap().comparison.as_ref().unwrap();
                if editor.pane != pane
                    || self.stack_top(view) != Some(layer)
                    || editor.target() != (*side, target)
                    || editor
                        .section_source(&self.documents, point.source())
                        .is_none()
                {
                    return Ok(JumpRestore::Unavailable);
                }
                if !editor.section_layout_ready(&self.documents) {
                    return Ok(JumpRestore::Waiting);
                }
                let editor = self.git.as_mut().unwrap().comparison.as_mut().unwrap();
                point.restore(editor, &mut self.documents);
                editor.restore_file_viewport(viewport, &self.documents);
            }
        }
        Ok(JumpRestore::Restored)
    }

    fn reopen_git_comparison(
        &mut self,
        layer: u64,
        pane: DocumentPane,
        target: &DiffTarget,
        layout: Layout,
    ) -> Result<bool> {
        let git = self
            .git
            .get_or_insert_with(|| GitWorkspace::new(self.pages.sibling(), false));
        match &mut git.query {
            ComparisonQuery::Idle => {
                git.read_comparison(ComparisonRequest {
                    view_id: Some(pane.view_id),
                    side: DiffSide::Unstaged,
                    target: target.clone(),
                    intent: ComparisonIntent::Jump { layer },
                });
                return Ok(false);
            }
            ComparisonQuery::Reading(_) | ComparisonQuery::Invalidated(_) => return Ok(false),
            ComparisonQuery::PreparingJump(_, editor) => {
                editor.poll_comparison(&self.documents);
                if !editor.section_layout_ready(&self.documents) {
                    return Ok(false);
                }
            }
        }
        let ComparisonQuery::PreparingJump(_, mut editor) = std::mem::take(&mut git.query) else {
            unreachable!("only a prepared comparison can be reopened");
        };
        self.reveal_stack_layer(layer)?;
        editor.change_layout(Some(layout));
        let git = self.git.as_mut().unwrap();
        git.comparison_layer = Some(layer);
        git.previous = Some(pane);
        git.comparison = Some(*editor);
        Ok(true)
    }

    fn can_reopen_comparison(
        &self,
        layer: u64,
        buffer: u64,
        target: &DiffTarget,
        state: &SessionSnapshot,
    ) -> bool {
        self.stack.layers.values().flatten().any(|entry| {
            entry.id == layer && matches!(entry.content, LayerContent::Document { buffer_id, .. } if buffer_id == buffer)
        }) && git_gutter::file_path(state, buffer).as_deref() == Some(target.path.as_str())
            && self.documents.contains(buffer)
            && !self.documents.is_reloading(buffer)
    }

    pub(in crate::workbench) fn cancel_pending_git_jump(&mut self) {
        if self
            .git
            .as_ref()
            .is_some_and(|git| git.query.jump_layer().is_some())
        {
            self.close_document_comparison();
        }
    }

    pub(super) fn complete_git_jump(
        &mut self,
        request: ComparisonRequest,
        layer: u64,
        outcome: GitComparisonOutcome,
        state: &SessionSnapshot,
    ) -> Result<()> {
        let Some(GitJump {
            comparison: Comparison::File { buffer, .. },
            target,
            ..
        }) = self.confirm_git_jump(layer)
        else {
            self.close_document_comparison();
            self.cancel_jump_replay();
            return Ok(());
        };
        if let GitComparisonOutcome::Document(document) = outcome
            && document.buffer_id == *buffer
            && let GitComparison::Unstaged {
                target: loaded,
                baseline,
            } = &document.comparison
            && loaded == target
            && self.can_reopen_comparison(layer, *buffer, target, state)
            && let Some(view_id) = request.view_id
            && self.stack_layer_view(layer) == Some(view_id)
        {
            let pane = DocumentPane {
                buffer_id: *buffer,
                view_id,
            };
            let lines = self.publish_git_worktree(
                &state.workspace_root,
                pane.buffer_id,
                &request.target.path,
                baseline,
            );
            let mut editor = DiffEditor::comparison(pane, document.comparison);
            editor.share_comparison_lines(lines);
            self.git.as_mut().unwrap().query =
                ComparisonQuery::PreparingJump(request, Box::new(editor));
            self.poll_git_jump(state)?;
            Ok(())
        } else {
            self.close_document_comparison();
            self.skip_git_jump(state)
        }
    }
}
