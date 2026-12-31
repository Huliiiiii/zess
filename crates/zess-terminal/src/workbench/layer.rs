use super::*;
use zess_plugin::review::{ReviewDraft, ReviewDraftTarget};
use zess_protocol::workspace_view::{WorkspaceDraft, WorkspaceDraftTarget};
use zess_text::TextBuffer;
use zess_ui::{CursorShape, Frame, MouseKind};

pub(super) const VIEW: u64 = 1;

pub(super) struct Draft {
    pub(super) target: WorkspaceDraftTarget,
    pub(super) text: TextBuffer,
    origin_y: usize,
    positions: Vec<Vec<usize>>,
    dragging: bool,
}

impl Draft {
    const fn new(target: WorkspaceDraftTarget, text: TextBuffer) -> Self {
        Self {
            target,
            text,
            origin_y: 0,
            positions: Vec::new(),
            dragging: false,
        }
    }

    pub(super) fn snapshot(&self, layer_id: u64) -> WorkspaceDraft {
        WorkspaceDraft {
            layer_id,
            target: self.target.clone(),
            text: self.text.text(),
            position: self.text.view(VIEW).workspace_state(),
        }
    }

    pub(super) fn mode(&self) -> &str {
        self.text.view(VIEW).mode()
    }
}

impl Workbench {
    pub(super) fn open_layer(&mut self, purpose: String, value: &str, inline: bool) -> Result<()> {
        self.open_draft(WorkspaceDraftTarget::Page { purpose, inline }, value)
    }

    pub(super) fn open_draft(&mut self, target: WorkspaceDraftTarget, value: &str) -> Result<()> {
        ensure!(
            !self.stack.has_editor(),
            "Return to the existing draft before opening another."
        );
        let mut text = self.documents.draft(value);
        text.execute(VIEW, TextCommand::Insert)?;
        self.pages.focus_changed();
        self.push_editor(EditorLayer::Draft(Box::new(Draft::new(target, text))));
        Ok(())
    }

    pub(super) fn restore_draft(&self, saved: &WorkspaceDraft) -> Result<(u64, Box<Draft>)> {
        let mut text = self.documents.draft(&saved.text);
        let position = &saved.position;
        text.restore_view(
            VIEW,
            &position.ranges,
            position.primary,
            &position.mode,
            position.scroll,
            position.horizontal_scroll,
        )?;
        Ok((
            saved.layer_id,
            Box::new(Draft::new(saved.target.clone(), text)),
        ))
    }

    pub(super) fn close_draft(&mut self) {
        if let Some((id, _)) = self.stack.draft() {
            self.remove_editor(id);
        }
    }

    pub(crate) fn reconcile_detached_drafts(&mut self, saved: Option<&WorkspaceView>) {
        // Detach was sent after the last checkpoint. The editor and review queue
        // may have changed owners independently before this terminal reattached.
        if saved.is_none_or(|view| view.draft.is_none()) {
            self.close_draft();
        }
        if saved.is_none_or(|view| view.review_drafts.is_empty()) {
            self.review.drafts.clear();
        }
    }

    pub(super) fn layer_command(&mut self, name: &str, effects: &mut Vec<Effect>) -> Result<bool> {
        let Some(draft) = self.active_draft_mut() else {
            return Ok(false);
        };
        if let Some(command) = TextCommand::parse(name) {
            let effect = draft.text.execute(VIEW, command)?;
            self.text_effect(TextTarget::Draft, effect, effects);
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) fn finish_draft(
        &mut self,
        command: &WriteOrQuit<'_>,
        effects: &mut Vec<Effect>,
    ) -> Result<bool> {
        let Some(draft) = self.active_draft() else {
            return Ok(false);
        };
        let cancel = matches!(command, WriteOrQuit::Quit { force: true });
        let purpose = match &draft.target {
            WorkspaceDraftTarget::Page { purpose, .. } => purpose,
            WorkspaceDraftTarget::Review(target) => {
                if !cancel {
                    ensure!(
                        matches!(command, WriteOrQuit::Write { path: None, .. }),
                        "Save the review draft with :w or discard it with :q!"
                    );
                    let review = ReviewDraft {
                        target: target.clone(),
                        body: draft.text.text(),
                    };
                    review.validate()?;
                    self.review.drafts.push(review);
                    effects.push(Effect::Notice(
                        "Draft saved. Use :review-send to publish.".into(),
                    ));
                }
                self.close_draft();
                return Ok(true);
            }
        };
        let purpose = purpose.clone();
        let body = draft.text.text();
        if let Some(action) = self.pages.submit_input(&purpose, None, &body, cancel)
            && let CommandAction::PagePrompt {
                subscription_id,
                purpose,
                ..
            } = &action
        {
            self.submitted_prompt = Some(SubmittedPrompt {
                subscription_id: *subscription_id,
                purpose: purpose.clone(),
                owner: PromptOwner::Draft(
                    self.active_editor_id()
                        .expect("the submitted draft owns the top layer"),
                ),
            });
            effects.push(Effect::Command(action));
        }
        Ok(true)
    }

    pub(super) fn layer_pending(&mut self, key: &str, effects: &mut Vec<Effect>) -> Result<bool> {
        let Some(draft) = self
            .active_draft_mut()
            .filter(|draft| draft.text.has_pending_input(VIEW))
        else {
            return Ok(false);
        };
        let effect = draft.text.input_text(VIEW, key)?;
        self.text_effect(TextTarget::Draft, effect, effects);
        Ok(true)
    }

    pub(super) fn layer_input(&mut self, key: &str, effects: &mut Vec<Effect>) -> Result<bool> {
        let Some(draft) = self.active_draft_mut() else {
            return Ok(false);
        };
        if draft.mode() == "insert" {
            let effect = draft.text.input_text(VIEW, key)?;
            self.text_effect(TextTarget::Draft, effect, effects);
        }
        Ok(true)
    }

    pub(super) fn layer_paste(&mut self, text: &str, effects: &mut Vec<Effect>) -> Result<bool> {
        let Some(draft) = self.active_draft_mut() else {
            return Ok(false);
        };
        let effect = draft.text.paste_text(VIEW, text)?;
        self.text_effect(TextTarget::Draft, effect, effects);
        Ok(true)
    }

    pub(super) fn layer_mouse(&mut self, event: &MouseEvent, scroll_lines: usize) -> bool {
        let Some(draft) = self.active_draft_mut() else {
            return false;
        };
        let line = usize::from(event.row).checked_sub(draft.origin_y);
        match event.kind {
            MouseKind::Release => draft.dragging = false,
            MouseKind::Drag if !draft.dragging => {}
            MouseKind::ScrollUp => draft.text.scroll_view(
                VIEW,
                0,
                -isize::try_from(scroll_lines).unwrap_or(isize::MAX),
            ),
            MouseKind::ScrollDown => {
                draft.text.scroll_view(
                    VIEW,
                    0,
                    isize::try_from(scroll_lines).unwrap_or(isize::MAX),
                );
            }
            _ => {
                if let Some(row) = line.and_then(|row| draft.positions.get(row))
                    && let Some(pos) = row.get(usize::from(event.column)).or_else(|| row.last())
                {
                    draft
                        .text
                        .select_at(VIEW, *pos, event.kind == MouseKind::Drag);
                    draft.dragging = true;
                }
            }
        }
        true
    }

    pub(super) fn render_layer(&mut self, frame: &mut Frame) {
        let height = usize::from(frame.height.saturating_sub(1));
        let Some(draft) = self.active_draft_mut() else {
            return;
        };
        let rows = if matches!(
            draft.target,
            WorkspaceDraftTarget::Page { inline: false, .. }
        ) {
            height
        } else {
            draft.text.line_count().min(height)
        };
        let rendered = draft
            .text
            .render(VIEW, usize::from(frame.width), rows, true);
        draft.positions = rendered.hit_positions;
        draft.origin_y = height.saturating_sub(rows);
        frame.rows.resize_with(height, Default::default);
        frame.rows.truncate(draft.origin_y);
        frame.rows.extend(rendered.rows);
        frame.cursor = rendered
            .cursor
            .and_then(|(x, y)| Some((x, u16::try_from(usize::from(y) + draft.origin_y).ok()?)));
        frame.cursor_shape = CursorShape::for_mode(draft.mode());
        match &draft.target {
            WorkspaceDraftTarget::Page { purpose, .. } => frame.status.clone_from(purpose),
            WorkspaceDraftTarget::Review(target) => {
                let label = match target {
                    ReviewDraftTarget::New(quote) => format!(
                        "Comment on {}:{}–{}",
                        quote.source.path().display(),
                        quote.start_line,
                        quote.end_line
                    ),
                    ReviewDraftTarget::Reply(id) => format!("Reply to {id}"),
                };
                frame.status = format!("{label} · :w save draft · :q! discard");
            }
        }
    }

    pub(crate) fn page_prompt_result(
        &mut self,
        id: u64,
        purpose: &str,
        outcome: &zess_protocol::CommandOutcome,
    ) {
        let Some(submission) = self
            .submitted_prompt
            .take_if(|pending| pending.subscription_id == id && pending.purpose == purpose)
        else {
            return;
        };
        if let zess_protocol::CommandOutcome::Failed { error } = outcome {
            self.editor.set_prompt_error(error.message.clone());
            return;
        }
        match submission.owner {
            PromptOwner::Draft(layer) => self.remove_editor(layer),
            PromptOwner::Minibuffer => {
                self.prompt = None;
                self.editor.reset_input();
            }
        }
    }
}
