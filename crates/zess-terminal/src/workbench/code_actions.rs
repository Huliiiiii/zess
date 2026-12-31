use zess_protocol::{
    CodeActionMenu, CodeActionMenuId, ProjectTransaction, SessionSnapshot, TextRange,
    workspace_view::DocumentPane,
};

use super::{CodeActionQuery, Effect, PromptTarget, Workbench};
use crate::editor::PickerItem;

fn code_action_category(kind: String) -> String {
    match kind.as_str() {
        "quickfix" => "Quick fix".into(),
        "refactor" => "Refactor".into(),
        "refactor.extract" => "Extract".into(),
        "refactor.inline" => "Inline".into(),
        "refactor.rewrite" => "Rewrite".into(),
        "source" => "Source".into(),
        "source.organizeImports" => "Organize imports".into(),
        "source.fixAll" => "Fix all".into(),
        _ => kind,
    }
}

impl Workbench {
    pub(super) fn code_action_query(&self, pane: DocumentPane) -> Option<CodeActionQuery> {
        self.documents.mode(pane.buffer_id, pane.view_id)?;
        let source = self.documents.language_source(pane)?;
        let text = self.documents.text(pane.buffer_id)?;
        let primary = text.view(pane.view_id).selection().primary();
        Some(CodeActionQuery {
            source,
            range: TextRange {
                anchor: primary.from(),
                head: primary.to(),
            },
        })
    }

    pub(crate) fn code_action_target(&self, state: &SessionSnapshot) -> Option<CodeActionQuery> {
        if self.terminal_unfocused
            || self.prompt.is_some()
            || self.active_draft().is_some()
            || self.editor.help_focused()
            || (self.editor.prompt_active() && !self.editor.command_prompt_active())
        {
            return None;
        }
        let pane = self.active_document(state)?;
        if self.documents.is_reloading(pane.buffer_id)
            || !matches!(
                self.documents.mode(pane.buffer_id, pane.view_id),
                Some("normal" | "select")
            )
            || !self.language_commands(pane, state).code_action
        {
            return None;
        }
        self.code_action_query(pane)
    }

    pub(super) fn code_action_source_is_current(
        &self,
        query: &CodeActionQuery,
        version: u64,
        state: &SessionSnapshot,
    ) -> bool {
        let pane = query.source.pane;
        self.active_document(state) == Some(pane)
            && self.code_action_query(pane).as_ref() == Some(query)
            && self.documents.synchronized_version(pane.buffer_id) == Some(version)
            && self.language_commands(pane, state).code_action
    }

    pub(crate) const fn code_action_menu(&self) -> Option<CodeActionMenuId> {
        match self.prompt {
            Some(PromptTarget::CodeActions { menu, .. }) => Some(menu),
            _ => None,
        }
    }

    pub(crate) fn invalidate_code_actions(&mut self, buffer_id: u64) -> bool {
        if matches!(&self.prompt, Some(PromptTarget::CodeActions { query, .. }) if query.source.pane.buffer_id == buffer_id)
        {
            self.close_code_actions();
            return true;
        }
        false
    }

    pub(crate) fn close_code_actions(&mut self) {
        if self.code_action_menu().is_some() {
            self.prompt = None;
            self.editor.close_external_prompt();
        }
    }

    pub(crate) fn show_code_actions(
        &mut self,
        query: CodeActionQuery,
        version: u64,
        CodeActionMenu { menu, items }: CodeActionMenu,
    ) {
        self.editor.open_picker(
            "Code actions".into(),
            items
                .into_iter()
                .map(|item| PickerItem {
                    title: item.title,
                    category: item
                        .kind
                        .filter(|kind| !kind.is_empty())
                        .map(code_action_category),
                    source: Some(item.server),
                    preferred: item.preferred,
                })
                .collect(),
        );
        self.prompt = Some(PromptTarget::CodeActions {
            query,
            version,
            menu,
        });
    }

    pub(crate) fn code_action_applied(
        &mut self,
        transaction: ProjectTransaction,
        error: Option<zess_error::ErrorReport>,
        state: &SessionSnapshot,
        focus: bool,
    ) -> Vec<Effect> {
        let count = transaction.documents.len();
        let mut effects = self.open_project_edits(transaction, state, focus);
        if let Some(error) = error {
            let files = if count == 1 { "file" } else { "files" };
            let mut message = format!("Changed {count} {files} before the code action failed.");
            effects.retain(|effect| {
                if let Effect::Notice(notice) = effect {
                    message.push(' ');
                    message.push_str(notice);
                    return false;
                }
                true
            });
            effects.push(Effect::Error(zess_error::ErrorReport {
                message,
                source: Some(Box::new(error)),
            }));
        }
        effects
    }
}
