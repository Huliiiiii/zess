use std::time::Instant;

use anyhow::{Context, Result};
use zess_error::ErrorReport;
use zess_plugin::{CommandContext, IdentityRegistry, KeyScopeId, ModeId};
use zess_protocol::{CodeActionMenuId, CodeActionPreview, CodeActionPreviewId, CommandAction};

use super::{
    Bindings, ClientEditor, ClientInput, Picker, PromptEvent, PromptKind,
    action_preview::ActionPreview,
};
use crate::{statusline::LOADING_DELAY, terminal_frame::sanitize};

pub(super) enum Preview {
    Closed,
    Waiting(CodeActionPreviewId, Instant),
    Ready(CodeActionPreviewId, Box<ActionPreview>),
}

impl Preview {
    pub(super) const fn active(&self) -> bool {
        !matches!(self, Self::Closed)
    }
}

impl Picker {
    pub(super) fn scopes(&self, identities: &IdentityRegistry) -> Vec<KeyScopeId> {
        let scope = |name| identities.intern_scope(name);
        if !self.preview.active() {
            return vec![scope("global"), scope("lsp-code-action-picker")];
        }
        let mut scopes = vec![scope("lsp-code-action-preview")];
        if let Preview::Ready(_, preview) = &self.preview {
            scopes.push(scope("lsp-code-action-preview-ready"));
            if preview.can_select() {
                scopes.push(scope("lsp-code-action-preview-select"));
            }
        }
        scopes
    }

    pub(super) fn hints(&self, bindings: &Bindings) -> Vec<String> {
        let scopes = self.scopes(bindings.keymap.identities());
        let keys = bindings
            .keymap
            .effective_bindings_ids(&scopes, ModeId::PROMPT);
        let context = CommandContext {
            scopes: &scopes,
            ..CommandContext::default()
        };
        let labels: &[(&str, &str)] = if self.preview.active() {
            &[
                ("code-action.back", "back"),
                ("code-action.apply", "apply"),
                ("help", "help"),
                ("code-action.toggle-change", "change"),
                ("code-action.toggle-file", "file"),
                ("code-action.toggle-all", "all"),
                ("code-action.previous-change", "prev"),
                ("code-action.next-change", "next"),
                ("code-action.page-up", "up"),
                ("code-action.page-down", "down"),
            ]
        } else {
            &[
                ("code-action.preview", "preview"),
                ("help", "help"),
                ("prompt.submit", "run"),
                ("prompt.cancel", "exit"),
            ]
        };
        labels
            .iter()
            .filter_map(|&(command, label)| {
                let key = bindings.command_key(&keys, context, command)?;
                Some(format!("{} {label}", sanitize(&key)))
            })
            .collect()
    }
}

pub(super) fn preview_command(
    picker: &mut Picker,
    error: &mut Option<String>,
    next_id: &mut u64,
    command: Option<&str>,
    width: u16,
    height: u16,
) -> Result<ClientInput> {
    if !picker.preview.active() {
        if picker.selection().is_some() {
            *next_id = next_id
                .checked_add(1)
                .context("code action preview ID sequence exhausted")?;
            picker.preview = Preview::Waiting(
                CodeActionPreviewId(*next_id),
                Instant::now() + LOADING_DELAY,
            );
            *error = None;
        }
    } else if command == Some("code-action.back") {
        picker.preview = Preview::Closed;
        *error = None;
    } else if let Preview::Ready(_, preview) = &mut picker.preview {
        *error = None;
        match command {
            Some("code-action.apply") => return Ok(ClientInput::Prompt(PromptEvent::Submit)),
            Some("code-action.previous-change") => preview.navigate(false),
            Some("code-action.next-change") => preview.navigate(true),
            Some("code-action.page-up") => preview.scroll_page(false, width, height),
            Some("code-action.page-down") => preview.scroll_page(true, width, height),
            Some("code-action.toggle-change") => preview.toggle_change(),
            Some("code-action.toggle-file") => preview.toggle_file(),
            Some("code-action.toggle-all") => preview.toggle_all(),
            _ => {}
        }
    }
    Ok(ClientInput::Consumed)
}

impl ClientEditor {
    pub(crate) fn preview_loading_deadline(&self) -> Option<Instant> {
        let PromptKind::Picker(picker) = &self.prompt.as_ref()?.kind else {
            return None;
        };
        match picker.preview {
            Preview::Waiting(_, deadline) => Some(deadline),
            _ => None,
        }
    }

    pub(super) fn preview_active(&self) -> bool {
        matches!(self.prompt.as_ref().map(|p| &p.kind), Some(PromptKind::Picker(picker)) if picker.preview.active())
    }

    // A reply can arrive while Help owns the prompt, including its own filter.
    fn action_picker(&mut self) -> Option<(&mut Picker, &mut Option<String>)> {
        let prompt = self
            .prompt
            .as_mut()
            .filter(|p| matches!(p.kind, PromptKind::Picker(_)))
            .or_else(|| self.help.as_mut()?.suspended.as_mut())?;
        let PromptKind::Picker(picker) = &mut prompt.kind else {
            return None;
        };
        Some((picker, &mut prompt.error))
    }

    pub(crate) fn requested_preview(&mut self) -> Option<(CodeActionPreviewId, usize)> {
        let (picker, _) = self.action_picker()?;
        match picker.preview {
            Preview::Closed => None,
            Preview::Waiting(id, _) | Preview::Ready(id, _) => Some((id, picker.selection()?)),
        }
    }

    pub(crate) fn receive_preview(
        &mut self,
        id: CodeActionPreviewId,
        result: Result<CodeActionPreview, ErrorReport>,
    ) -> bool {
        let Some((picker, error)) = self.action_picker() else {
            return false;
        };
        if !matches!(picker.preview, Preview::Waiting(expected, _) if expected == id) {
            return false;
        }
        let item = picker
            .selected_item()
            .expect("waiting for a preview preserves the selected action");
        picker.preview = match result {
            Ok(data) if data.files.iter().any(|file| !file.changes.is_empty()) => Preview::Ready(
                id,
                Box::new(ActionPreview::new(
                    item.title.clone(),
                    item.source.clone().unwrap_or_default(),
                    data,
                )),
            ),
            Ok(_) => {
                *error = Some("This code action has no text changes to preview".into());
                Preview::Closed
            }
            Err(report) => {
                *error = Some(sanitize(&format!("{report:#}")).into_owned());
                Preview::Closed
            }
        };
        true
    }

    pub(crate) fn picker_action(&mut self, menu: CodeActionMenuId) -> Option<CommandAction> {
        let index = self.picker_selection()?;
        let (picker, error) = self.action_picker()?;
        match &picker.preview {
            Preview::Closed => Some(CommandAction::ApplyCodeAction { menu, index }),
            Preview::Waiting(..) => None,
            Preview::Ready(preview, changes) => {
                let Some(selection) = changes.selection() else {
                    *error = Some("Select at least one change to apply".into());
                    return None;
                };
                Some(CommandAction::ApplyCodeActionPreview {
                    menu,
                    preview: *preview,
                    selection,
                })
            }
        }
    }
}
