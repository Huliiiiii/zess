#[cfg(test)]
mod tests;

use zess_protocol::document::{DocumentOrigin, DocumentSelection, ScriptDocument};

use super::*;

pub(crate) struct PendingScript {
    target: CommandTarget,
    name: String,
    argument: Value,
    source: LanguageSource,
    selection: DocumentSelection,
}

impl PendingScript {
    pub(crate) const fn buffer_id(&self) -> u64 {
        self.source.pane.buffer_id
    }

    fn invoke(self, version: u64) -> CommandAction {
        CommandAction::Invoke {
            target: self.target,
            name: self.name,
            argument: self.argument,
            document: Some(ScriptDocument {
                version,
                origin: DocumentOrigin {
                    view_id: self.source.pane.view_id,
                    selection: self.selection,
                },
            }),
        }
    }

    pub(crate) fn prepare(self, documents: &Documents) -> Option<CommandAction> {
        let version = documents.synchronized_version(self.buffer_id())?;
        (documents.language_source(self.source.pane)? == self.source).then(|| self.invoke(version))
    }
}

impl Workbench {
    pub(super) fn script_invocation(
        &self,
        state: &SessionSnapshot,
        target: CommandTarget,
        name: String,
        argument: Value,
    ) -> Result<Effect> {
        if let CommandTarget::View { buffer_id, .. } | CommandTarget::Document { buffer_id } =
            &target
            && self.active_draft().is_none()
            && !self.editor.help_focused()
            && matches!(
                self.active_surface(),
                PaneSurface::Document { .. } | PaneSurface::EditorDocument(_)
            )
            && let Some(pane) = self.active_document(state)
            && let Some(source) = self.documents.language_source(pane)
            && let Some(view) = self.documents.view_state(pane.buffer_id, pane.view_id)
        {
            ensure!(
                *buffer_id == pane.buffer_id,
                "the script target has changed"
            );
            let script = PendingScript {
                target,
                name,
                argument,
                source,
                selection: DocumentSelection {
                    ranges: view.ranges,
                    primary: view.primary,
                },
            };
            return Ok(match self.documents.synchronized_version(pane.buffer_id) {
                Some(version) => Effect::Command(script.invoke(version)),
                None => Effect::PendingScript(script),
            });
        }
        Ok(Effect::Command(CommandAction::Invoke {
            target,
            name,
            argument,
            document: None,
        }))
    }
}
