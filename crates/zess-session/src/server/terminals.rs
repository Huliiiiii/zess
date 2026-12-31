use std::collections::HashMap;

use anyhow::Result;
use zess_protocol::{ServerInstanceId, ServerMessage, workspace_view::WorkspaceView};

use super::{Connection, ConnectionRole, OperationTable, PublishedState, publish_resources};
use crate::Session;

pub(super) struct Terminal {
    pub(super) published: PublishedState,
    pub(super) context_epoch: u64,
    pub(super) workspace_view: Option<WorkspaceView>,
    pub(super) opened_paths: bool,
}

pub(super) struct Terminals {
    clients: HashMap<String, Terminal>,
    last_workspace_client: Option<String>,
    next_context_epoch: u64,
    binding_revision: (u64, u64),
}

impl Terminals {
    pub(super) fn new(session: &Session, context_epoch: u64) -> Self {
        Self {
            clients: HashMap::new(),
            last_workspace_client: None,
            next_context_epoch: context_epoch,
            binding_revision: session.binding_revision(),
        }
    }

    pub(super) fn get_mut(&mut self, client: &str) -> Option<&mut Terminal> {
        self.clients.get_mut(client)
    }

    pub(super) fn restart_owner(&self) -> Option<&str> {
        self.last_workspace_client.as_deref()
    }

    pub(super) fn view(&self, client: &str) -> Option<&WorkspaceView> {
        self.clients.get(client)?.workspace_view.as_ref()
    }

    pub(super) fn has_page_editor(&self, client: &str) -> bool {
        self.clients[client]
            .workspace_view
            .as_ref()
            .is_some_and(|view| view.draft.is_some())
    }

    pub(super) fn draft_owners(&self) -> impl Iterator<Item = &str> {
        self.clients.iter().filter_map(|(client, terminal)| {
            terminal.workspace_view.as_ref()?.draft.as_ref()?;
            Some(client.as_str())
        })
    }

    fn inherit_workspace_view(&mut self, previous: &str) -> Option<WorkspaceView> {
        let view = self.clients.get_mut(previous)?.workspace_view.as_mut()?;
        // Layouts can be copied, but only the terminal resuming the draft owns it.
        let draft = view.draft.take();
        let mut restored = view.clone();
        restored.draft = draft;
        if let Some(layer) = restored.page_document.take() {
            if let Some(panes) = &mut restored.text_panes {
                panes.replace_buffer(layer.buffer_id, layer.previous.buffer_id);
            }
            restored.page_document_position = None;
        }
        Some(restored)
    }

    pub(super) fn attach(
        &mut self,
        session: &mut Session,
        client: &str,
        server_instance: &ServerInstanceId,
        another_attached: bool,
        initial_documents: bool,
    ) -> Option<&mut Terminal> {
        if !session.resume_page_editor(client, initial_documents) {
            return None;
        }
        let previous = self.last_workspace_client.take();
        let workspace_view = if another_attached || self.clients.contains_key(client) {
            None
        } else {
            let owner = if initial_documents {
                session.claim_page_editor(client).or(previous)
            } else {
                previous
            };
            owner
                .and_then(|owner| self.inherit_workspace_view(&owner))
                .or_else(|| session.restored_view.take())
        };
        Some(self.clients.entry(client.to_owned()).or_insert_with(|| {
            let restore_buffer = workspace_view
                .as_ref()
                .and_then(|view| view.text_panes.as_ref())
                .map(|panes| panes.active().buffer_id);
            session.select_client(client, restore_buffer);
            let terminal = Terminal {
                published: PublishedState::new(session, server_instance.clone()),
                context_epoch: self.next_context_epoch,
                workspace_view,
                opened_paths: false,
            };
            self.next_context_epoch += 1;
            terminal
        }))
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "disconnect takes ownership of the removed connection and drops its transport after detaching"
    )]
    pub(super) fn disconnect(
        &mut self,
        connection: Connection,
        session: &mut Session,
        operations: &OperationTable,
        remaining: &[Connection],
    ) -> bool {
        let Some(client) = connection.role.client() else {
            return false;
        };
        session.select_client(client, None);
        session.cancel_command_confirmation();
        session.cancel_commit_editor();
        session.cancel_review_jump();
        let workspace_view = self.clients[client].workspace_view.as_ref();
        connection.detach_resources(session, workspace_view, |id| {
            operations.retains_page_document(id)
        });
        if !matches!(connection.role, ConnectionRole::RestartingClient { .. })
            && !session.has_deferred_page_editor(client)
            && !remaining.iter().any(|other| other.role.attached())
        {
            self.last_workspace_client = Some(client.clone());
        }
        true
    }

    pub(super) fn publish_updates(
        &mut self,
        session: &mut Session,
        connections: &mut [Connection],
        operations: &mut OperationTable,
        mut refresh_documents: bool,
    ) -> Result<()> {
        for output in session.poll_plugin_operations() {
            if let Some((owner, _)) = output
                .completed_operations
                .first()
                .and_then(|result| result.operation_id.rsplit_once(':'))
                && self.clients.contains_key(owner)
            {
                session.select_client(owner, None);
                session.apply_plugin_operation(output);
                refresh_documents = true;
            }
        }
        let shared = session.poll_shared_changes();
        let revision = session.binding_revision();
        let bindings_changed = revision != self.binding_revision;
        self.binding_revision = revision;
        for client in self.clients.keys() {
            session.select_client(client, None);
            refresh_documents |= session.tick_client(&shared);
        }
        for (client, terminal) in &mut self.clients {
            session.select_client(client, None);
            let connection = connections.iter_mut().find(|connection| {
                matches!(&connection.role, ConnectionRole::Attached { client: owner } if owner == client)
            });
            let mut connection = connection;
            let mut changed = refresh_documents;
            if let Some(connection) = connection.as_deref_mut() {
                if bindings_changed {
                    connection.send(&ServerMessage::Bindings(session.binding_catalog()))?;
                }
                changed |= connection.send_clipboard_effects(session)?;
                if connection.terminal_focus.take_refresh() {
                    session.refresh_resource_projections();
                    changed = true;
                }
                publish_resources(session, Some(connection))?;
            } else {
                publish_resources(session, None)?;
            }
            for message in session.take_language_server_messages() {
                if let Some(connection) = connection.as_deref_mut() {
                    connection.send(&message)?;
                }
            }
            let completed = session.take_operation_completions();
            if changed || !completed.is_empty() {
                let delta = terminal.published.refresh(session);
                if let Some(connection) = connection.as_deref_mut() {
                    if let Some(delta) = &delta {
                        connection.send(delta)?;
                    }
                    connection.publish_documents(session)?;
                }
            }
            for (token, outcome) in completed {
                if let Some((owner, request_id, result)) =
                    operations.complete(&token, outcome, terminal.published.revision)
                    && owner == client
                    && let Some(connection) = connection.as_deref_mut()
                {
                    connection.send(&ServerMessage::CommandResult {
                        request_id,
                        server_instance: terminal.published.server_instance.clone(),
                        result,
                    })?;
                }
            }
        }
        Ok(())
    }
}
