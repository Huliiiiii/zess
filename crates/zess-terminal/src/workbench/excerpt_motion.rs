use zess_text::{ExcerptMotion, TextBuffer};

use super::*;

impl Workbench {
    fn navigation_source(&self, state: &SessionSnapshot) -> Option<(&TextBuffer, u64)> {
        if let Some((text, _)) = self.active_git_baseline() {
            return Some((text, BASELINE_VIEW));
        }
        let pane = self.active_document(state)?;
        Some((self.documents.text(pane.buffer_id)?, pane.view_id))
    }

    pub(super) fn excerpt_motion(&mut self, name: &str, state: &SessionSnapshot) -> Result<bool> {
        if !matches!(
            self.active_surface(),
            PaneSurface::Excerpts(_) | PaneSurface::ProjectDiff
        ) || self.git_sidebar_focused()
        {
            return Ok(false);
        }
        let Some(command) = TextCommand::parse(name) else {
            return Ok(false);
        };
        let Some((text, id)) = self.navigation_source(state) else {
            return Ok(false);
        };
        let view = text.view(id);
        if !matches!(view.mode(), "normal" | "select") || view.selection_count() != 1 {
            return Ok(false);
        }
        let count = view.command_count().value();
        let motion = match command {
            TextCommand::SearchForward | TextCommand::SearchBackward => {
                let kind = if command == TextCommand::SearchBackward {
                    TextPromptKind::SearchBackward
                } else {
                    TextPromptKind::SearchForward
                };
                let origin = self.jump_location();
                self.cancel_active_command(state);
                self.prompt = Some(PromptTarget::ExcerptSearch(kind, origin));
                self.editor.open_prompt(
                    kind.prompt_label().into(),
                    String::new(),
                    &["global".into()],
                    None,
                );
                return Ok(true);
            }
            TextCommand::SearchNext | TextCommand::SearchPrevious => {
                let Some(pattern) = self
                    .documents
                    .registers()
                    .search_pattern()
                    .filter(|pattern| !pattern.is_empty())
                else {
                    return Ok(false);
                };
                ExcerptMotion::search(
                    text,
                    &pattern,
                    command == TextCommand::SearchPrevious,
                    count.unwrap_or(1),
                )?
            }
            _ => {
                let Some(motion) = ExcerptMotion::new(command, count, view.viewport_height())
                else {
                    return Ok(false);
                };
                motion
            }
        };
        if (matches!(self.active_surface(), PaneSurface::Excerpts(_))
            && command == TextCommand::SelectAll)
            || (matches!(self.active_surface(), PaneSurface::ProjectDiff)
                && matches!(command, TextCommand::PageHalfDown | TextCommand::PageHalfUp)
                && view.mode() == "normal"
                && self.git_project_selection_mode().is_none())
        {
            return Ok(false);
        }
        let origin = command
            .starts_jump()
            .then(|| self.jump_location())
            .flatten();
        self.apply_excerpt_motion(command, motion, origin)?;
        Ok(true)
    }

    fn apply_excerpt_motion(
        &mut self,
        command: TextCommand,
        motion: ExcerptMotion,
        origin: Option<JumpLocation>,
    ) -> Result<()> {
        match self.active_surface() {
            PaneSurface::Excerpts(id) => {
                self.stack.excerpts.get_mut(&id).unwrap().navigate(
                    &mut self.documents,
                    motion,
                    command.starts_jump(),
                )?;
                self.record_jump(origin);
                Ok(())
            }
            PaneSurface::ProjectDiff => self.start_project_motion(command, motion, origin),
            _ => Ok(()),
        }
    }

    pub(super) fn notify_excerpt_search(
        &mut self,
        kind: TextPromptKind,
        event: PromptEvent,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) {
        let Some(PromptTarget::ExcerptSearch(_, origin)) = self.prompt.take() else {
            return;
        };
        if let Some(location) = &origin
            && let Err(error) = self.cancel_search_preview(location, state)
        {
            effects.push(Effect::Error(zess_error::ErrorReport::capture(&error)));
            self.editor.reset_input();
            return;
        }
        let pattern = self.editor.prompt_text().to_owned();
        let backward = kind == TextPromptKind::SearchBackward;
        let mut motion = None;
        if !matches!(event, PromptEvent::Cancel)
            && !pattern.is_empty()
            && let Some((text, _)) = self.navigation_source(state)
        {
            match ExcerptMotion::search(text, &pattern, backward, 1) {
                Ok(search) => motion = Some(search),
                Err(error) if matches!(event, PromptEvent::Submit) => {
                    self.editor.set_prompt_error(error.to_string());
                    self.prompt = Some(PromptTarget::ExcerptSearch(kind, origin));
                    return;
                }
                Err(_) => {}
            }
        }
        let history = if matches!(event, PromptEvent::Changed) {
            self.prompt = Some(PromptTarget::ExcerptSearch(kind, origin));
            None
        } else {
            self.editor.reset_input();
            if matches!(event, PromptEvent::Submit) {
                self.documents.registers().set_search_pattern(pattern);
            }
            origin
        };
        let command = if backward {
            TextCommand::SearchPrevious
        } else {
            TextCommand::SearchNext
        };
        if let Some(motion) = motion
            && let Err(error) = self.apply_excerpt_motion(command, motion, history)
        {
            effects.push(Effect::Error(zess_error::ErrorReport::capture(&error)));
        }
    }
}
