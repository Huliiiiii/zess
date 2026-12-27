use std::ops::ControlFlow;

use anyhow::{Context, Result};
use zess_error::ErrorReport;
use zess_protocol::{ClientMessage, ServerMessage, SessionStatus};

use crate::{
    ClientConnection, ClientExit, ClientUiState, Clipboard, RemoteStateCache,
    client_commands::ReplayAfter,
    client_connection::{AttachMetadata, ClientSnapshot, SnapshotSource, StateUpdate},
    terminal_frame::sanitize,
    workbench,
};

use super::{ClientScreen, ClientSession};

impl<C: Clipboard> ClientSession<C> {
    #[expect(
        clippy::too_many_lines,
        reason = "The message batch applies snapshots, resource updates, command results, and exit notifications in wire order to the same client session."
    )]
    pub(super) fn receive(
        &mut self,
        connection: ClientConnection,
        screen: &ClientScreen,
        ui: &mut ClientUiState,
        opening_files: bool,
    ) -> Result<ControlFlow<ClientExit, ClientConnection>> {
        let (mut connection, messages) = connection.poll(ui)?;
        for message in messages {
            let Some(message) = screen.focus.filter_message(message) else {
                continue;
            };
            match message {
                ServerMessage::Hello { .. } => anyhow::bail!("unexpected duplicate zess Hello"),
                message @ (ServerMessage::AttachPending
                | ServerMessage::Attached { .. }
                | ServerMessage::Snapshot { .. }
                | ServerMessage::AttachConfirmed
                | ServerMessage::Delta { .. }) => {
                    let (next, update) =
                        connection.accept_state(message, self.remote.as_ref(), ui)?;
                    connection = next;
                    if self
                        .publish_state(update, &mut connection, screen, ui, opening_files)?
                        .is_break()
                    {
                        break;
                    }
                }
                ServerMessage::Bindings(catalog) => {
                    self.workbench.statuslines.invalidate();
                    self.workbench.set_catalog(catalog);
                    ui.dirty = true;
                }
                ServerMessage::Document(event) => {
                    let state = self
                        .remote
                        .as_ref()
                        .context("document arrived before Session snapshot")?;
                    self.effects
                        .extend(self.workbench.apply_document(event, &state.state)?);
                    ui.dirty = true;
                }
                ServerMessage::CodeActions { id, result } => {
                    if let Some(active) = connection.attached_mut() {
                        self.code_actions.receive(id, result, active)?;
                    }
                }
                ServerMessage::CodeActionPreview {
                    menu,
                    preview,
                    result,
                } => {
                    ui.dirty |= self.code_actions.receive_preview(
                        &mut self.workbench,
                        menu,
                        preview,
                        result,
                    );
                }
                ServerMessage::RefreshCodeActions { buffer_id } => {
                    if let Some(active) = connection.attached_mut() {
                        self.code_actions.refresh(buffer_id, active)?;
                        ui.dirty |= self.workbench.invalidate_code_actions(buffer_id);
                    }
                }
                ServerMessage::InlayHints {
                    view_id,
                    request,
                    result,
                } => {
                    match self
                        .workbench
                        .documents
                        .receive_inlay_hints(view_id, &request, result)
                    {
                        Ok(changed) => ui.dirty |= changed,
                        Err(error) => ui.show_error(error),
                    }
                }
                ServerMessage::RefreshInlayHints { buffer_id } => {
                    ui.dirty |= self.workbench.documents.refresh_inlay_hints(buffer_id);
                }
                ServerMessage::FormattedStatusline { id, result } => {
                    match self.workbench.statuslines.receive(id, result) {
                        Ok(changed) => ui.dirty |= changed,
                        Err(error) => ui.show_error(error),
                    }
                }
                ServerMessage::Chunk { .. } => {
                    unreachable!("the connection assembles message chunks")
                }
                ServerMessage::Resource { update } => {
                    let state = self
                        .remote
                        .as_ref()
                        .context("resource arrived before Session snapshot")?;
                    self.effects
                        .extend(self.workbench.apply_resource(update, &state.state)?);
                    ui.dirty = true;
                }
                ServerMessage::ResourceForFocusGeneration { .. } => {
                    unreachable!("resource focus generation was handled before dispatch")
                }
                ServerMessage::ResourceCacheInvalidated { entries, reason } => {
                    self.workbench.invalidate_resource_cache(&entries, reason);
                    ui.dirty = true;
                }
                ServerMessage::WorkspaceViewSaved => self.positions.acknowledge()?,
                message @ ServerMessage::CommandResult { .. } => {
                    if let Some(remote) = &self.remote {
                        self.effects.extend(self.commands.receive_result(
                            message,
                            &mut connection,
                            remote,
                            &mut self.workbench,
                            ui,
                        )?);
                    }
                }
                ServerMessage::RestartReady { plan } => {
                    return Ok(ControlFlow::Break(
                        self.detach.restart_ready(plan, connection)?,
                    ));
                }
                ServerMessage::RestartDenied { reason } => {
                    self.detach.restart_denied()?;
                    ui.show_error(ErrorReport::message(reason));
                }
                ServerMessage::Detached { disposition } => {
                    return Ok(ControlFlow::Break(
                        self.detach.complete(disposition, &mut connection)?,
                    ));
                }
                ServerMessage::ClipboardWrite { text } => self.clipboard.copy(false, text),
                ServerMessage::ClipboardWritePrimary { text } => self.clipboard.copy(true, text),
                ServerMessage::ClipboardRead { id, primary } => {
                    if connection.attached()
                        && let Some(state) = &self.remote
                    {
                        self.clipboard
                            .read(state.server_instance.clone(), id, primary);
                    }
                }
                ServerMessage::Rejected { reason } => {
                    connection = connection.fail(anyhow::anyhow!(
                        "zess server rejected the client: {}",
                        sanitize(&reason)
                    ));
                    ui.dirty = true;
                    break;
                }
                ServerMessage::Exited => {
                    connection.wait_for_server_exit()?;
                    return Ok(ControlFlow::Break(ClientExit::Quit));
                }
                ServerMessage::Status { .. } => anyhow::bail!("unexpected server status response"),
                ServerMessage::PluginResult { .. } => anyhow::bail!("unexpected plugin response"),
            }
        }
        Ok(ControlFlow::Continue(connection))
    }

    fn publish_state(
        &mut self,
        update: StateUpdate,
        connection: &mut ClientConnection,
        screen: &ClientScreen,
        ui: &mut ClientUiState,
        opening_files: bool,
    ) -> Result<ControlFlow<()>> {
        match update {
            StateUpdate::Unchanged => {}
            StateUpdate::Disconnected => return Ok(ControlFlow::Break(())),
            StateUpdate::AwaitingConfirmation(catalog) => {
                self.workbench.statuslines.invalidate();
                self.workbench.set_catalog(catalog);
            }
            StateUpdate::Delta(next_state) => {
                self.synchronize_snapshot(next_state, ui);
                ui.dirty = true;
            }
            StateUpdate::Snapshot { snapshot, catalog } => {
                self.workbench.statuslines.invalidate();
                if let Some(catalog) = catalog {
                    self.workbench.set_catalog(catalog);
                }
                self.publish_snapshot(snapshot, connection, screen, ui, opening_files)?;
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    fn publish_snapshot(
        &mut self,
        ClientSnapshot {
            snapshot: next_state,
            source,
        }: ClientSnapshot,
        connection: &mut ClientConnection,
        screen: &ClientScreen,
        ui: &mut ClientUiState,
        opening_files: bool,
    ) -> Result<()> {
        self.commands
            .workspace_snapshot(&next_state.state.workspace);
        let reconnecting = self.remote.is_some();
        let keep_local_position = self.remote.as_ref().is_some_and(|previous| {
            !self.workbench.detach_synchronized()
                || !self
                    .positions
                    .is_saved(&self.workbench.workspace_view(&previous.state))
        });
        self.synchronize_snapshot(next_state, ui);

        let remote = self
            .remote
            .as_ref()
            .expect("the accepted snapshot has been published");
        match source {
            SnapshotSource::Attachment(AttachMetadata {
                epoch,
                workspace_view,
                documents,
            }) => {
                let previous_epoch = self.workbench.pages.attach(epoch, &remote.server_instance);
                if reconnecting {
                    self.workbench.reconnect();
                    if previous_epoch == epoch && self.detach.awaiting_detach_reply() {
                        self.workbench
                            .reconcile_detached_drafts(workspace_view.as_ref());
                    }
                    if let Some(saved) = &workspace_view {
                        self.workbench
                            .pages
                            .restore_pending_file_edits(&saved.modified_models);
                    }
                }
                let state = &remote.state;
                if (!reconnecting || (previous_epoch != epoch && !keep_local_position))
                    && let Some(saved) = &workspace_view
                {
                    self.workbench.restore(saved, state)?;
                    if !reconnecting && opening_files {
                        self.workbench.focus_opened(state);
                    }
                }
                for document in documents {
                    self.workbench.documents.mark_subscribed(document.buffer_id);
                    self.effects.extend(self.workbench.apply_document(
                        zess_protocol::document::DocumentEvent::Snapshot(document),
                        state,
                    )?);
                }
                self.positions.attach(workspace_view);
                self.detach.reattached();
                self.clipboard.attach(&remote.server_instance);
                let active = connection
                    .attached_mut()
                    .expect("the attachment has been accepted");
                if let Some(message) = screen.focus.message() {
                    active.send(&message)?;
                }
                active.stream.attached();
                ui.notice = active.stream.take_attach_notice().map(SessionStatus::from);
                if ui.notice.is_none()
                    && let Some(error) =
                        zess_text::HelixSyntaxProvider::shared().configuration_error()
                {
                    let report = ErrorReport::capture(error);
                    if !state.status.errors.contains(&report) {
                        ui.show_error(report);
                    }
                }
                if reconnecting {
                    self.commands.expire_code_actions(ui);
                }
                self.commands.query_outstanding(
                    active,
                    &remote.server_instance,
                    &ReplayAfter::Attach,
                )?;
                let (width, height) = screen.size;
                active.send(&ClientMessage::Resize { width, height })?;
                self.workbench.resize_pages(width, height);
            }
            SnapshotSource::Refresh | SnapshotSource::Resync => {
                if matches!(source, SnapshotSource::Resync)
                    && let Some(active) = connection.attached_mut()
                {
                    self.commands.query_outstanding(
                        active,
                        &remote.server_instance,
                        &ReplayAfter::Resync,
                    )?;
                }
                if ui
                    .notice
                    .as_ref()
                    .is_some_and(|notice| notice.errors.is_empty())
                {
                    ui.notice = None;
                }
            }
        }
        ui.dirty = true;
        Ok(())
    }

    fn synchronize_snapshot(&mut self, next_state: RemoteStateCache, ui: &mut ClientUiState) {
        ui.observe_session_errors(self.remote.as_ref(), &next_state.state.status);
        if self.workbench.documents.pending_stages().any(|(id, ..)| {
            !next_state
                .state
                .buffers
                .iter()
                .any(|buffer| buffer.id == id)
        }) {
            self.effects.push_back(workbench::Effect::IndexWriteFailed);
        }
        self.effects
            .extend(self.workbench.synchronize(&next_state.state));
        self.remote = Some(next_state);
    }
}
