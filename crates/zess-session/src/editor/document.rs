use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use zess_error::ErrorReport;
use zess_plugin::{BufferId, PluginHost};
use zess_protocol::SessionStatus;
use zess_protocol::document::{
    DocumentChange, DocumentHistoryAction, DocumentOrigin, DocumentSnapshot,
};
use zess_protocol::resource::DocumentStage;
use zess_text::TextBuffer;

use super::{Buffer, Session};

impl PluginHost for Session {
    fn save_workspace_document(&mut self, path: &str) -> Result<()> {
        if let Some(buffer) = self.workspace_document_at(&self.workspace.join(path)) {
            self.save_stage_document(buffer)?;
        }
        Ok(())
    }
}

impl Session {
    pub(crate) fn document(&self, buffer: BufferId) -> Option<&TextBuffer> {
        match self.buffers.get(&buffer)? {
            Buffer::Text(text) | Buffer::Snapshot { text, .. } => Some(text),
            _ => None,
        }
    }

    fn editable_document(&mut self, buffer: BufferId) -> Result<&mut TextBuffer> {
        let Some(Buffer::Text(text)) = self.buffers.get_mut(&buffer) else {
            bail!("buffer {buffer} is not an editable text buffer");
        };
        Ok(text)
    }

    pub(crate) fn document_snapshot(&mut self, buffer_id: BufferId) -> Option<DocumentSnapshot> {
        let (Buffer::Text(text) | Buffer::Snapshot { text, .. }) =
            self.buffers.get_mut(&buffer_id)?
        else {
            return None;
        };
        Some(DocumentSnapshot {
            buffer_id,
            version: text.document_version(),
            modified: text.modified(),
            language: text.language_id().map(str::to_owned),
            text: text.text(),
            history: text.replica_history(self.client_state.client_replica),
            readonly: text.readonly(),
            path: text.path().map(|p| p.to_string_lossy().into_owned()),
        })
    }

    pub(super) fn discard_document(
        &mut self,
        buffer: BufferId,
    ) -> Result<zess_protocol::CommandOutcome> {
        use zess_protocol::CommandOutcome;

        ensure!(
            self.document_visible_to_client(buffer),
            "document is private to another client"
        );
        if self.drafts.contains(buffer) {
            self.close_draft(buffer, true)?;
            return Ok(CommandOutcome::PageDocumentClosed { buffer_id: buffer });
        }
        let editing = self.client_state.stack_documents.contains(&buffer)
            || self
                .parked_clients
                .values()
                .any(|client| client.stack_documents.contains(&buffer));
        if editing {
            return Ok(CommandOutcome::Applied);
        }
        if self
            .client_state
            .resources
            .fullscreen_documents
            .contains(&buffer)
        {
            self.finish_file_layer(buffer, true)?;
            return Ok(CommandOutcome::PageDocumentClosed { buffer_id: buffer });
        }

        let text = self.editable_document(buffer)?;
        if text.path().is_some() {
            // Workspace lists and subscriptions can still refer to this ID.
            text.discard_changes()?;
            self.client_state.status = self.finish_document_reload(buffer);
            return Ok(CommandOutcome::Applied);
        }

        let replacement = self
            .projected_client_workspace()
            .buffers
            .into_iter()
            .find(|&id| {
                id != buffer && self.is_switchable_buffer(id) && self.document(id).is_some()
            })
            .unwrap_or_else(|| self.add_scratch_buffer());
        let text = self
            .buffers
            .get_mut(&replacement)
            .and_then(Buffer::text)
            .expect("the replacement scratch or workspace document is editable");
        // A disconnected host may still point at an unnamed buffer inherited on attach.
        for client in self.parked_clients.values_mut() {
            client.replace_scratch(buffer, replacement, text);
            client.forget_buffer(buffer, replacement, Some(replacement));
        }
        self.client_state.replace_scratch(buffer, replacement, text);
        self.forget_workspace_buffer(buffer, replacement);
        self.client_state.resources.workspace_changed = true;
        Ok(CommandOutcome::ScratchDiscarded {
            buffer_id: buffer,
            replacement,
        })
    }

    pub(crate) fn edit_document(
        &mut self,
        buffer: BufferId,
        changes: &[DocumentChange],
        origin: Option<&DocumentOrigin>,
    ) -> Result<(u64, bool)> {
        let client = self.client_state.client_replica;
        let document = self.editable_document(buffer)?;
        document.apply_document_changes(changes, origin, client)?;
        Ok((document.document_version(), document.modified()))
    }

    pub(crate) fn change_document_history(
        &mut self,
        buffer: BufferId,
        action: &DocumentHistoryAction,
    ) -> Result<(u64, bool)> {
        let text = self.editable_document(buffer)?;
        text.apply_document_history(action)?;
        Ok((text.document_version(), text.modified()))
    }

    pub(crate) fn observe_git_write(
        &self,
        snapshot: &mut zess_git::GitWorktreeSnapshot,
        affected: &[String],
    ) -> Result<zess_git::GitStageUpdate> {
        let mut services = self.services.borrow_mut();
        let base = services.observe_git_write(snapshot, Some(affected))?;
        Ok(zess_git::GitStageUpdate {
            worktree: snapshot.worktree.clone(),
            workspace: snapshot.workspace.clone(),
            scan: snapshot.scan,
            delta: base
                .as_ref()
                .and_then(|base| services.git_worktree_delta(snapshot, base)),
        })
    }

    pub(crate) fn start_document_stage(
        &self,
        buffer: BufferId,
        request: DocumentStage,
    ) -> Result<zess_services::DocumentStageTask> {
        let text = self
            .document(buffer)
            .context("the stage target is closed")?;
        let path = text.path().context("staging requires a file buffer")?;
        self.services.borrow().start_document_stage(
            path.to_owned(),
            text.text(),
            request.index,
            request.changes,
        )
    }

    pub(crate) fn save_stage_document(&mut self, buffer: BufferId) -> Result<u64> {
        let Some(Buffer::Text(text)) = self.buffers.get(&buffer) else {
            bail!("staging requires an editable text buffer");
        };
        ensure!(
            text.has_saved_file_snapshot()
                && text
                    .path()
                    .is_some_and(|path| path.starts_with(&self.workspace)),
            "staging requires an existing workspace file"
        );
        let version = text.document_version();
        if text.modified() {
            self.save_document(buffer, version, None)
        } else {
            Ok(version)
        }
    }

    pub(super) fn set_document_language(&mut self, buffer: BufferId, argument: &str) -> Result<()> {
        let text = self
            .buffers
            .get_mut(&buffer)
            .and_then(Buffer::text)
            .context("command requires a text buffer")?;
        if argument.is_empty() {
            self.client_state.status = text.language_id().unwrap_or("text").into();
        } else {
            text.set_language((argument != "text").then_some(argument))?;
        }
        Ok(())
    }

    pub(super) fn reload_document(
        &mut self,
        buffer: BufferId,
        path: &Path,
        version: u64,
    ) -> Result<(u64, SessionStatus)> {
        let filesystem = self.services.borrow().file_system();
        let text = self.editable_document(buffer)?;
        ensure!(
            text.path() == Some(path),
            "buffer path changed; refresh before reloading"
        );
        ensure!(
            text.document_version() == version,
            "buffer version changed; refresh before reloading"
        );
        let (target, contents) = filesystem
            .read_text_file(path)
            .with_context(|| format!("read {}", path.display()))?;
        text.reload_contents(target, &contents);
        let version = text.document_version();
        Ok((version, self.finish_document_reload(buffer)))
    }

    pub(super) fn finish_document_reload(&mut self, buffer: BufferId) -> SessionStatus {
        let mut status = SessionStatus::from("File reloaded");
        if let Err(error) = self.rebind_file_watch(buffer) {
            status
                .errors
                .push(ErrorReport::capture(&error.context("file watch")));
        }
        self.services.borrow_mut().invalidate_fs();
        if let Err(error) = self.refresh_context_plugins() {
            status.errors.push(ErrorReport::capture(
                &error.context("refresh context plugins"),
            ));
        }
        status
    }

    pub(super) fn write_document(
        &mut self,
        buffer: BufferId,
        path: Option<&str>,
    ) -> Result<&mut TextBuffer> {
        ensure!(
            !self.drafts.contains(buffer),
            "drafts cannot be written to disk"
        );
        ensure!(
            path.is_none() || self.client_state.commit_message_buffer() != Some(buffer),
            "save the Git commit message to its original file"
        );
        let path = path
            .map(|path| {
                let path = Path::new(path);
                if !self.is_switchable_buffer(buffer) {
                    return Ok(self.absolute(path));
                }

                let path = self.document_path(path);
                if let Some(owner) = self.workspace_document_at(&path)
                    && owner != buffer
                {
                    bail!("{} is already open in buffer {owner}", path.display());
                }
                Ok(path)
            })
            .transpose()?;
        let text = self.editable_document(buffer)?;
        text.save(path.as_deref())?;
        Ok(text)
    }

    pub(crate) fn save_document(
        &mut self,
        buffer: BufferId,
        version: u64,
        path: Option<&str>,
    ) -> Result<u64> {
        let text = self.editable_document(buffer)?;
        ensure!(
            text.document_version() == version,
            "buffer version changed; refresh before saving"
        );
        if self.drafts.contains(buffer) {
            ensure!(path.is_none(), "drafts cannot be written to disk");
            return self.save_draft(buffer, version);
        }
        let saved = self.write_document(buffer, path)?.document_version();
        self.language_server_saved(buffer);
        self.services.borrow_mut().invalidate_fs();
        if let Err(error) = self.rebind_file_watch(buffer) {
            self.client_state.status = "buffer saved".into();
            self.client_state
                .status
                .errors
                .push(zess_error::ErrorReport::capture(
                    &error.context("file watch"),
                ));
        }
        Ok(saved)
    }
}
