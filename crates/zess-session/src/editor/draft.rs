#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use zess_plugin::{BufferId, SessionRequest};
use zess_protocol::{ClientAction, ClientActionKind};
use zess_script::{DraftSnapshot, ScriptRuntime};
use zess_text::TextBuffer;

use super::{Buffer, Session};

struct Draft {
    namespace: String,
    key: String,
    on_save: String,
    context: Value,
    initial_version: u64,
    saved_version: Option<u64>,
}

#[derive(Default)]
pub(super) struct Drafts(HashMap<BufferId, Draft>);

impl Drafts {
    pub(super) fn contains(&self, id: BufferId) -> bool {
        self.0.contains_key(&id)
    }

    pub(super) fn key(&self, id: BufferId) -> Option<&str> {
        self.0.get(&id).map(|draft| draft.key.as_str())
    }

    pub(super) fn modified(&self, buffers: &BTreeMap<BufferId, Buffer>) -> bool {
        self.0
            .keys()
            .any(|id| matches!(&buffers[id], Buffer::Text(text) if text.modified()))
    }
}

impl Session {
    fn draft_is_open(&self, id: BufferId) -> bool {
        self.client_state.open_drafts.contains(&id)
            || self
                .parked_clients
                .values()
                .any(|client| client.open_drafts.contains(&id))
    }

    fn unclaimed_draft(&self, id: BufferId, draft: &Draft) -> bool {
        draft.saved_version.is_none()
            && !self.draft_is_open(id)
            && self.document(id).is_some_and(|text| {
                text.document_version() == draft.initial_version && !text.modified()
            })
    }

    pub(super) fn validate_draft_handlers(&self, runtime: &ScriptRuntime) -> Result<()> {
        for (&id, draft) in &self.drafts.0 {
            if !self.unclaimed_draft(id, draft) {
                runtime.validate_draft_handler(&draft.on_save).with_context(|| {
                    format!(
                        "configuration would remove save handler {} for retained draft {}; release it before reloading",
                        draft.on_save, draft.key
                    )
                })?;
            }
        }
        Ok(())
    }

    pub(super) fn release_unclaimed_drafts(&mut self, runtime: &ScriptRuntime) {
        let removed = self
            .drafts
            .0
            .iter()
            .filter_map(|(&id, draft)| {
                (self.unclaimed_draft(id, draft)
                    && runtime.validate_draft_handler(&draft.on_save).is_err())
                .then_some(id)
            })
            .collect::<Vec<_>>();
        for id in removed {
            self.drafts.0.remove(&id);
            self.buffers.remove(&id);
        }
    }

    pub(super) fn session_request(&mut self, request: SessionRequest) -> Result<()> {
        match request {
            SessionRequest::OpenDraft {
                namespace,
                key,
                initial_text,
                on_save,
                context,
            } => self.open_draft(namespace, key, initial_text, on_save, context),
            SessionRequest::ReleaseDraft {
                namespace,
                key,
                id,
                version,
            } => self.release_draft(&namespace, &key, id, version),
        }
    }

    fn open_draft(
        &mut self,
        namespace: String,
        key: String,
        initial_text: String,
        on_save: String,
        context: Value,
    ) -> Result<()> {
        ensure!(!key.trim().is_empty(), "a draft needs a nonempty key");
        let existing = self
            .drafts
            .0
            .iter()
            .find(|(_, draft)| draft.namespace == namespace && draft.key == key);
        let buffer_id = if let Some((&id, draft)) = existing {
            ensure!(draft.on_save == on_save, "draft save handler changed");
            id
        } else {
            let text = TextBuffer::with_capabilities(
                &initial_text,
                self.services.borrow().file_system(),
                self.syntax_provider.clone(),
            );
            let initial_version = text.document_version();
            let id = self.add_buffer(Buffer::Text(text));
            self.drafts.0.insert(
                id,
                Draft {
                    namespace,
                    key,
                    on_save,
                    context,
                    initial_version,
                    saved_version: None,
                },
            );
            id
        };
        if !self.client_state.open_drafts.insert(buffer_id) {
            return Ok(());
        }
        self.client_state.resources.workspace_changed = true;
        let id = self.id();
        self.client_state.client_actions.push(ClientAction {
            id,
            kind: ClientActionKind::OpenFileLayer { buffer_id },
        });
        Ok(())
    }

    pub(super) fn save_draft(&mut self, id: BufferId, version: u64) -> Result<u64> {
        ensure!(
            self.client_state.open_drafts.contains(&id),
            "draft is closed"
        );
        let draft = &self.drafts.0[&id];
        let snapshot = DraftSnapshot {
            id,
            key: draft.key.clone(),
            version,
            text: self.document(id).unwrap().text(),
            context: draft.context.clone(),
        };
        self.scripts
            .as_mut()
            .context("draft plugin unavailable")?
            .save_draft(&draft.on_save, snapshot)?;
        let text = self
            .buffers
            .get_mut(&id)
            .and_then(Buffer::text)
            .expect("an open draft owns a text document");
        text.finish_document_edit();
        text.mark_history_saved(text.history_revision());
        self.drafts.0.get_mut(&id).unwrap().saved_version = Some(version);
        self.client_state.resources.workspace_changed = true;
        Ok(text.document_version())
    }

    pub(super) fn close_draft(&mut self, id: BufferId, force: bool) -> Result<()> {
        ensure!(
            self.client_state.open_drafts.contains(&id),
            "draft is not open here"
        );
        ensure!(
            force || !self.document(id).unwrap().modified(),
            "unsaved draft; :w or :q!"
        );
        self.client_state.open_drafts.remove(&id);
        self.client_state.client_actions.retain(|action| {
            !matches!(action.kind, ClientActionKind::OpenFileLayer { buffer_id } if buffer_id == id)
        });
        self.client_state.resources.workspace_changed = true;
        Ok(())
    }

    fn release_draft(
        &mut self,
        namespace: &str,
        key: &str,
        id: BufferId,
        version: u64,
    ) -> Result<()> {
        let draft = self
            .drafts
            .0
            .get(&id)
            .context("draft is no longer available")?;
        ensure!(
            draft.namespace == namespace
                && draft.key == key
                && draft.saved_version == Some(version),
            "draft identity or saved version changed"
        );
        ensure!(!self.draft_is_open(id), "the draft is still open");
        ensure!(
            !self.document(id).unwrap().modified(),
            "the draft has unsaved changes"
        );
        self.drafts.0.remove(&id);
        self.buffers.remove(&id);
        Ok(())
    }
}
