#[cfg(test)]
mod tests;

use anyhow::ensure;
use zess_protocol::{
    CommandTarget,
    document::{DocumentOrigin, DocumentSelection, ScriptDocument},
};

use super::*;

impl Session {
    pub(super) fn script_command(
        &mut self,
        name: &str,
        argument: &Value,
        source: Option<(&CommandTarget, Option<&ScriptDocument>)>,
    ) -> Result<CommandOutput> {
        let runtime = self
            .scripts
            .as_mut()
            .context("plugin runtime unavailable")?;
        if !runtime.is_script_command(name) {
            return runtime.command(name, argument);
        }
        match source {
            Some((
                CommandTarget::Page {
                    subscription_id,
                    input,
                },
                _,
            )) => {
                let (view, buffer) = self
                    .page_event_source(*subscription_id)
                    .context("page subscription no longer exists")?;
                self.scripts.as_mut().unwrap().command_on_items(
                    name,
                    argument,
                    buffer,
                    view,
                    &input.selection,
                )
            }
            Some((
                CommandTarget::View { buffer_id, .. } | CommandTarget::Document { buffer_id },
                Some(document),
            )) => {
                ensure!(
                    self.document_visible_to_client(*buffer_id),
                    "document is private to another client"
                );
                let Some(Buffer::Text(text) | Buffer::Snapshot { text, .. }) =
                    self.buffers.get_mut(buffer_id)
                else {
                    bail!("script target is not a text document");
                };
                ensure!(
                    document.version == text.document_version(),
                    "the document changed before the script command ran"
                );
                self.scripts.as_mut().unwrap().command_on_document(
                    name,
                    argument,
                    *buffer_id,
                    text,
                    &document.origin,
                    self.client_state.client_replica,
                )
            }
            Some((_, None)) => runtime.command(name, argument),
            None => {
                let view = &self.client_state.views[&self.client_state.focus];
                let buffer = view.location.buffer;
                let Some(text) = self.buffers.get_mut(&buffer).and_then(Buffer::text) else {
                    return runtime.command_on_items(
                        name,
                        argument,
                        buffer,
                        view.id,
                        &view.location.selection,
                    );
                };
                let selection = text.view(view.id).workspace_state();
                let origin = DocumentOrigin {
                    view_id: view.id,
                    selection: DocumentSelection {
                        ranges: selection.ranges,
                        primary: selection.primary,
                    },
                };
                runtime.command_on_document(name, argument, buffer, text, &origin, None)
            }
        }
    }
}
