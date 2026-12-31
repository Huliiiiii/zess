use super::*;
use zess_protocol::editor_events::{EditorEvent, EditorSelection, EventSource};

#[cfg(test)]
mod tests;

impl Workbench {
    fn event_source(&self, state: &SessionSnapshot) -> Option<EventSource> {
        // A manager has no Session buffer. Its pane still carries the covered document's ID.
        if self.active_manager().is_some() {
            return None;
        }
        if let Some(subscription_id) = self.pages.subscription() {
            return Some(EventSource::Page {
                subscription_id,
                slot_id: self.pages.event_slot().map(str::to_owned),
            });
        }
        if let Some(pane) = self.active_document(state) {
            return Some(EventSource::View {
                buffer_id: pane.buffer_id,
                view_id: pane.view_id,
            });
        }
        let view = host_view(state)?;
        Some(EventSource::View {
            buffer_id: view.buffer_id,
            view_id: view.view_id,
        })
    }

    fn event_selection(&self, state: &SessionSnapshot) -> Option<(EventSource, EditorSelection)> {
        let source = self.event_source(state)?;
        let selection = if let Some(draft) = self.active_draft() {
            EditorSelection::Text {
                cursors: draft.text.selections(layer::VIEW),
            }
        } else {
            match &source {
                EventSource::Page { .. } => self.pages.event_selection()?,
                EventSource::View { buffer_id, view_id } => {
                    if let Some(text) = self.documents.text(*buffer_id) {
                        EditorSelection::Text {
                            cursors: text.selections(*view_id),
                        }
                    } else if let ViewSelection::Items { ids, primary } =
                        &host_view(state)?.selection
                    {
                        EditorSelection::Items {
                            selection: zess_plugin::ItemSelection {
                                primary: primary.clone(),
                                selected: ids.clone(),
                                anchor: primary.clone(),
                            },
                        }
                    } else {
                        return None;
                    }
                }
            }
        };
        Some((source, selection))
    }

    fn with_editor_events(
        &mut self,
        state: &SessionSnapshot,
        key: Option<&str>,
        apply: impl FnOnce(&mut Self) -> Result<Vec<Effect>>,
    ) -> Result<Vec<Effect>> {
        let input = key.filter(|_| state.editor_hooks.input && !self.editor.picker_active());
        if input.is_none() && !state.editor_hooks.selection_changed {
            return apply(self);
        }
        let before = state
            .editor_hooks
            .selection_changed
            .then(|| self.event_selection(state))
            .flatten();
        let mut effects = match apply(self) {
            Ok(effects) => effects,
            Err(error) => vec![Effect::Error(zess_error::ErrorReport::capture(&error))],
        };
        if let Some(key) = input
            && let Some(source) = self.event_source(state)
            && !matches!(source, EventSource::View { buffer_id, .. } if self.documents.is_reloading(buffer_id))
        {
            effects.push(Effect::Command(CommandAction::Observe {
                source,
                event: EditorEvent::Input { key: key.into() },
            }));
        }
        if state.editor_hooks.selection_changed
            && let Some(after) = self.event_selection(state)
            && before.as_ref() != Some(&after)
        {
            let (source, selection) = after;
            effects.push(Effect::Command(CommandAction::Observe {
                source,
                event: EditorEvent::SelectionChanged { selection },
            }));
        }
        Ok(effects)
    }

    pub(super) fn apply_file_edit(
        &mut self,
        pane: DocumentPane,
        edit: FileEdit,
        effects: &mut Vec<Effect>,
    ) -> Result<()> {
        let DocumentPane { buffer_id, view_id } = pane;
        if self.documents.is_waiting_for_document(buffer_id)
            && let Some(DocumentEditor::File(layer)) = self.active_document_editor_mut()
            && layer.pane == pane
        {
            layer.waiting_edit = Some(edit);
            return Ok(());
        }
        let effect = match edit {
            FileEdit::Command(command) => {
                let origin = self.begin_motion(command);
                let effect = self.documents.execute(buffer_id, view_id, command)?;
                self.finish_text_input(pane.into(), effect, origin, effects);
                return Ok(());
            }
            FileEdit::Count(digit) => {
                self.documents.edit(buffer_id, view_id, |text| {
                    text.push_command_count(view_id, digit);
                    Ok(TextEffect::default())
                })?;
                return Ok(());
            }
            FileEdit::Paste(text) => self.documents.paste(buffer_id, view_id, &text)?,
        };
        self.text_effect(pane, effect, effects);
        Ok(())
    }

    pub(crate) fn resume_file_edit(
        &mut self,
        pane: DocumentPane,
        edit: FileEdit,
        state: &SessionSnapshot,
    ) -> Result<Vec<Effect>> {
        self.with_editor_events(state, None, |this| {
            let mut effects = Vec::new();
            this.apply_file_edit(pane, edit, &mut effects)?;
            Ok(effects)
        })
    }

    pub(crate) fn key(
        &mut self,
        key: &str,
        state: &SessionSnapshot,
        width: u16,
    ) -> Result<Vec<Effect>> {
        self.cancel_document_jump();
        self.with_editor_events(state, Some(key), |this| this.apply_key(key, state, width))
    }

    pub(crate) fn mouse(
        &mut self,
        event: &MouseEvent,
        state: &SessionSnapshot,
        width: u16,
        height: u16,
    ) -> Result<Vec<Effect>> {
        // Release completes the click that may have just started a navigation.
        if event.kind != MouseKind::Release {
            self.cancel_document_jump();
        }
        self.with_editor_events(state, None, |this| {
            this.apply_mouse(event, state, width, height)
        })
    }

    pub(crate) fn paste(
        &mut self,
        text: impl Into<String>,
        state: &SessionSnapshot,
    ) -> Result<Vec<Effect>> {
        self.cancel_document_jump();
        self.with_editor_events(state, None, |this| this.apply_paste(text.into(), state))
    }

    pub(crate) fn paste_clipboard(
        &mut self,
        id: u64,
        result: Result<String>,
        state: &SessionSnapshot,
    ) -> Result<Vec<Effect>> {
        self.with_editor_events(state, None, |this| {
            Ok(this.apply_paste_clipboard(id, result, state))
        })
    }
}
