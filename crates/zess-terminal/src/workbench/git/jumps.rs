use super::*;
use zess_protocol::workspace_view::{DiffFocus, LayerContent};
use zess_text::TrackedSelection;

#[derive(Clone, PartialEq)]
pub(in crate::workbench) struct GitJump {
    side: DiffSide,
    target: DiffTarget,
    comparison: Comparison,
    point: GitPoint,
}

#[derive(Clone, PartialEq)]
enum Comparison {
    Project { combined: bool },
    File { buffer: u64 },
}

#[derive(Clone, PartialEq)]
pub(super) struct GitPoint {
    focus: DiffFocus,
    selection: TrackedSelection,
}

impl GitPoint {
    fn capture(
        editor: &mut DiffEditor,
        documents: &mut Documents,
        selection: Option<zess_text::Selection>,
    ) -> Option<Self> {
        let follows_current = editor.follows_current();
        let (focus, text, view) = if let Some(text) = editor.active_baseline_mut() {
            let focus = if follows_current {
                DiffFocus::SplitDeletion
            } else {
                DiffFocus::Baseline
            };
            (focus, text, BASELINE_VIEW)
        } else {
            let DocumentPane { buffer_id, view_id } = editor.pane;
            documents.position(buffer_id, view_id)?;
            (DiffFocus::Current, documents.text_mut(buffer_id)?, view_id)
        };
        let selection =
            text.track_selection(selection.unwrap_or_else(|| text.view(view).selection().clone()));
        Some(Self { focus, selection })
    }

    const fn source(&self) -> SectionSource {
        if self.focus.is_baseline() {
            SectionSource::Baseline
        } else {
            SectionSource::Current
        }
    }

    pub(super) fn restore(&self, editor: &mut DiffEditor, documents: &mut Documents) {
        editor.restore_jump_selection(documents, self.focus, self.selection.selection());
    }
}

impl Workbench {
    pub(in crate::workbench) fn git_jump_location(
        &mut self,
        pane: DocumentPane,
        selection: Option<zess_text::Selection>,
    ) -> Option<GitJump> {
        let project = self.project_diff_pane(pane.view_id);
        let git = self.git.as_mut()?;
        let comparison = if project {
            Comparison::Project {
                combined: git.project()?.active_combined(),
            }
        } else {
            Comparison::File {
                buffer: pane.buffer_id,
            }
        };
        let editor = git.active_editor_mut(pane)?;
        let point = GitPoint::capture(editor, &mut self.documents, selection)?;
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
            Comparison::Project { combined } => {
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
                project.restore_jump(file, *side, combined, point, &mut self.documents);
                self.sync_git_project_sidebar();
                self.activate_git_project();
            }
            Comparison::File { buffer } => {
                let Some(editor) = self.git.as_ref().and_then(|git| git.comparison.as_ref()) else {
                    if *side != DiffSide::Unstaged
                        || !self.can_reopen_comparison(layer, buffer, target, state)
                        || self
                            .git
                            .as_ref()
                            .is_some_and(|git| !matches!(git.query, ComparisonQuery::Idle))
                    {
                        return Ok(JumpRestore::Unavailable);
                    }
                    let git = self
                        .git
                        .get_or_insert_with(|| GitWorkspace::new(self.pages.sibling(), false));
                    git.read_comparison(ComparisonRequest {
                        view_id: Some(view),
                        side: *side,
                        target: target.clone(),
                        intent: ComparisonIntent::Jump {
                            layer,
                            buffer,
                            point: point.clone(),
                        },
                    });
                    return Ok(JumpRestore::Waiting);
                };
                if editor.pane
                    != (DocumentPane {
                        view_id: view,
                        buffer_id: buffer,
                    })
                    || self.stack_top(view) != Some(layer)
                    || editor.target() != (*side, target)
                    || editor
                        .section_source(&self.documents, point.source())
                        .is_none()
                {
                    return Ok(JumpRestore::Unavailable);
                }
                self.reveal_stack_layer(layer)?;
                let editor = self.git.as_mut().unwrap().comparison.as_mut().unwrap();
                point.restore(editor, &mut self.documents);
            }
        }
        Ok(JumpRestore::Restored)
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
        if let Some(git) = &self.git
            && let ComparisonQuery::Reading(request) | ComparisonQuery::Invalidated(request) =
                &git.query
            && matches!(request.intent, ComparisonIntent::Jump { .. })
        {
            self.close_document_comparison();
        }
    }

    pub(super) fn complete_git_jump(
        &mut self,
        request: &ComparisonRequest,
        layer: u64,
        buffer: u64,
        outcome: GitComparisonOutcome,
        state: &SessionSnapshot,
    ) -> Result<()> {
        if !self.confirm_git_jump(layer) {
            self.close_document_comparison();
            self.cancel_jump_replay();
            return Ok(());
        }
        if let GitComparisonOutcome::Document(document) = outcome
            && document.buffer_id == buffer
            && matches!(&document.comparison, GitComparison::Unstaged { target, .. } if *target == request.target)
            && self.can_reopen_comparison(layer, buffer, &request.target, state)
            && self.stack_layer_view(layer) == request.view_id
        {
            self.reveal_stack_layer(layer)?;
            self.git.as_mut().unwrap().comparison_layer = Some(layer);
            self.open_git_comparison(buffer, document.comparison, request, state);
            self.finish_git_jump(layer, true, state)
        } else {
            self.close_document_comparison();
            self.finish_git_jump(layer, false, state)
        }
    }
}
