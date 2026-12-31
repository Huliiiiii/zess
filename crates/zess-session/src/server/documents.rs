use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    ops::ControlFlow,
};

use anyhow::Result;
use zess_protocol::{
    ServerMessage, SessionSnapshot,
    document::{DocumentEvent, DocumentRequest, DocumentSnapshot},
    workspace_view::WorkspaceView,
};
use zess_text::TextBuffer;

use super::{Connection, Session};

#[derive(PartialEq, Eq)]
pub(super) struct DocumentState {
    version: u64,
    language: Option<String>,
    path: Option<std::path::PathBuf>,
}

impl DocumentState {
    fn from_buffer(buffer: &TextBuffer) -> Self {
        Self {
            version: buffer.document_version(),
            language: buffer.language_id().map(str::to_owned),
            path: buffer.path().map(ToOwned::to_owned),
        }
    }

    fn matches(&self, buffer: &TextBuffer) -> bool {
        self.version == buffer.document_version()
            && self.language.as_deref() == buffer.language_id()
            && self.path.as_deref() == buffer.path()
    }
}

impl Connection {
    fn subscribe_document(
        &mut self,
        session: &mut Session,
        buffer_id: u64,
    ) -> Option<DocumentSnapshot> {
        if !session.document_visible_to_client(buffer_id) {
            return None;
        }
        let buffer = session.document(buffer_id)?;
        self.subscribed_documents
            .insert(buffer_id, DocumentState::from_buffer(buffer));
        session.document_snapshot(buffer_id)
    }

    fn send_document(&mut self, event: DocumentEvent) -> Result<()> {
        for part in event.into_wire_events() {
            self.send(&ServerMessage::Document(part))?;
        }
        Ok(())
    }

    pub(super) fn publish_documents(&mut self, session: &mut Session) -> Result<()> {
        let mut changed = Vec::new();
        self.subscribed_documents.retain(|&id, known| {
            if !session.document_visible_to_client(id) {
                return false;
            }
            let Some(buffer) = session.document(id) else {
                return false;
            };
            if !known.matches(buffer) {
                *known = DocumentState::from_buffer(buffer);
                changed.push(id);
            }
            true
        });
        for buffer in changed {
            self.send_document(DocumentEvent::Snapshot(
                session.document_snapshot(buffer).unwrap(),
            ))?;
        }
        Ok(())
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "The server keeps the latest receipt per client and document so it can resend the staged outcome without allocating it separately."
)]
enum Receipt {
    Applied {
        version: u64,
        modified: bool,
    },
    Saved {
        version: u64,
    },
    Staging {
        version: u64,
        task: zess_services::DocumentStageTask,
    },
    StageFailed {
        version: u64,
        error: anyhow::Error,
    },
    Staged {
        version: u64,
        snapshot: zess_git::IndexSnapshot,
        git_worktree: Result<zess_git::GitStageUpdate, zess_error::ErrorReport>,
    },
    Conflict,
    Failed(anyhow::Error),
}

impl Receipt {
    fn event(&self, buffer_id: u64, sequence: u64, session: &mut Session) -> DocumentEvent {
        match self {
            Self::Applied { version, modified } => DocumentEvent::Applied {
                buffer_id,
                sequence,
                version: *version,
                modified: *modified,
            },
            Self::Saved { version } => DocumentEvent::Saved {
                buffer_id,
                sequence,
                version: *version,
            },
            Self::Staging { .. } => unreachable!("staging has no receipt until it completes"),
            Self::StageFailed { version, error } => DocumentEvent::StageFailed {
                buffer_id,
                sequence,
                version: *version,
                error: zess_error::ErrorReport::capture(error),
            },
            Self::Staged {
                version,
                snapshot,
                git_worktree,
            } => DocumentEvent::Staged {
                buffer_id,
                sequence,
                version: *version,
                snapshot: snapshot.clone(),
                git_worktree: git_worktree.clone(),
            },
            Self::Conflict => match session.document_snapshot(buffer_id) {
                Some(current) => DocumentEvent::Conflict {
                    buffer_id,
                    sequence,
                    current,
                },
                None => DocumentEvent::Failed {
                    buffer_id,
                    sequence,
                    error: zess_error::ErrorReport::message(format!(
                        "document {buffer_id} is no longer open"
                    )),
                },
            },
            Self::Failed(error) => DocumentEvent::Failed {
                buffer_id,
                sequence,
                error: zess_error::ErrorReport::capture(error),
            },
        }
    }
}

struct DocumentReceipt {
    sequence: u64,
    request_hash: u64,
    outcome: Receipt,
}

impl DocumentReceipt {
    fn check_request(
        previous: Option<&Self>,
        session: &mut Session,
        buffer_id: u64,
        sequence: u64,
        request_hash: u64,
    ) -> ControlFlow<Option<DocumentEvent>> {
        let rejection = if let Some(previous) = previous
            && sequence == previous.sequence
        {
            if previous.request_hash == request_hash {
                if matches!(previous.outcome, Receipt::Staging { .. }) {
                    return ControlFlow::Break(None);
                }
                return ControlFlow::Break(Some(
                    previous.outcome.event(buffer_id, sequence, session),
                ));
            }
            "document sequence already identifies a different operation"
        } else if previous
            .is_some_and(|previous| matches!(previous.outcome, Receipt::Staging { .. }))
        {
            "document staging is still in progress"
        } else if sequence == 0 || previous.is_some_and(|previous| sequence < previous.sequence) {
            "document operation has already been superseded"
        } else {
            return ControlFlow::Continue(());
        };
        ControlFlow::Break(Some(DocumentEvent::Failed {
            buffer_id,
            sequence,
            error: zess_error::ErrorReport::message(rejection),
        }))
    }
}

// The client sends the next operation for a document only after receiving the
// preceding receipt. Keep its watermark and outcome across connection loss.
#[derive(Default)]
pub(super) struct DocumentOperations {
    clients: HashMap<String, HashMap<u64, DocumentReceipt>>,
}

impl DocumentOperations {
    pub(super) fn blocks_restart(
        &self,
        client: Option<&str>,
        target: zess_plugin::RestartTarget,
    ) -> bool {
        self.clients.iter().any(|(owner, receipts)| {
            (Some(owner.as_str()) == client || target == zess_plugin::RestartTarget::Session)
                && receipts
                    .values()
                    .any(|receipt| matches!(receipt.outcome, Receipt::Staging { .. }))
        })
    }

    pub(super) fn reset_client(&mut self, client: &str) {
        self.clients.remove(client);
    }

    fn prune(&mut self, session: &Session) {
        self.clients.retain(|_, receipts| {
            receipts.retain(|&id, receipt| {
                matches!(receipt.outcome, Receipt::Staging { .. }) || session.document(id).is_some()
            });
            !receipts.is_empty()
        });
    }

    pub(super) fn poll_stages(
        &mut self,
        session: &mut Session,
        connections: &mut [Connection],
    ) -> Result<()> {
        for (client, documents) in &mut self.clients {
            for (&id, receipt) in documents {
                let Receipt::Staging { version, task } = &receipt.outcome else {
                    continue;
                };
                let Some(result) = task.poll() else {
                    continue;
                };
                receipt.outcome = match result {
                    Ok(write) => Receipt::Staged {
                        version: *version,
                        git_worktree: write
                            .git_worktree
                            .and_then(|mut snapshot| {
                                session.observe_git_write(&mut snapshot, &write.index_paths)
                            })
                            .map_err(|error| {
                                zess_error::ErrorReport::capture(
                                    &error.context("refresh Git status after staging"),
                                )
                            }),
                        snapshot: write.value,
                    },
                    Err(error) => Receipt::StageFailed {
                        version: *version,
                        error,
                    },
                };
                if let Some(connection) = connections.iter_mut().find(|connection| {
                    matches!(connection.role, super::ConnectionRole::Attached { .. })
                        && connection.role.client() == Some(client)
                }) {
                    connection.send_document(receipt.outcome.event(
                        id,
                        receipt.sequence,
                        session,
                    ))?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn subscribe_initial_documents(
        &mut self,
        session: &mut Session,
        connection: &mut Connection,
        state: &SessionSnapshot,
        workspace_view: Option<&WorkspaceView>,
    ) -> Vec<DocumentSnapshot> {
        self.prune(session);
        let focused = state
            .views
            .iter()
            .find(|view| Some(view.view_id) == state.focused_view);
        let mut buffers = state
            .layout
            .iter()
            .filter_map(|area| area.view_id.map(|_| area.buffer_id))
            .chain(focused.map(|view| view.buffer_id))
            .collect::<Vec<_>>();
        if let Some(view) = workspace_view
            && let Some(panes) = &view.text_panes
        {
            let closed_layer = view
                .page_document
                .filter(|layer| session.document(layer.buffer_id).is_none());
            let restored = panes
                .panes()
                .into_iter()
                .map(|pane| match closed_layer {
                    Some(layer) if pane.buffer_id == layer.buffer_id => layer.previous.buffer_id,
                    _ => pane.buffer_id,
                })
                .collect::<Vec<_>>();
            if restored
                .iter()
                .all(|&buffer| session.document(buffer).is_some())
            {
                buffers.extend(restored);
            }
        }
        if let Some(view) = workspace_view {
            buffers.extend(view.stack_documents());
        }
        buffers.sort_unstable();
        buffers.dedup();
        buffers
            .into_iter()
            .filter_map(|buffer| connection.subscribe_document(session, buffer))
            .collect()
    }

    pub(super) fn request(
        &mut self,
        session: &mut Session,
        connection: &mut Connection,
        request: DocumentRequest,
    ) -> Result<()> {
        let (buffer_id, sequence, version) = match &request {
            DocumentRequest::Read { buffer_id } => {
                return self.read_document(session, connection, *buffer_id);
            }
            DocumentRequest::Edit {
                buffer_id,
                sequence,
                base_version,
                ..
            }
            | DocumentRequest::History {
                buffer_id,
                sequence,
                base_version,
                ..
            } => (*buffer_id, *sequence, *base_version),
            DocumentRequest::Save {
                buffer_id,
                sequence,
                version,
                ..
            }
            | DocumentRequest::Stage {
                buffer_id,
                sequence,
                version,
                ..
            } => (*buffer_id, *sequence, *version),
            DocumentRequest::Chunk { .. } => {
                unreachable!("chunks are assembled by the connection decoder")
            }
        };
        if !session.document_visible_to_client(buffer_id) {
            return connection.send_document(DocumentEvent::Failed {
                buffer_id,
                sequence,
                error: zess_error::ErrorReport::message(format!(
                    "document {buffer_id} is no longer open"
                )),
            });
        }
        let client = connection
            .role
            .client()
            .expect("document requests should come from an attached client");
        let documents = self.clients.entry(client.clone()).or_default();
        let mut hasher = DefaultHasher::new();
        request.hash(&mut hasher);
        let request_hash = hasher.finish();
        match DocumentReceipt::check_request(
            documents.get(&buffer_id),
            session,
            buffer_id,
            sequence,
            request_hash,
        ) {
            ControlFlow::Continue(()) => {}
            ControlFlow::Break(Some(event)) => return connection.send_document(event),
            ControlFlow::Break(None) => return Ok(()),
        }

        let result = match session.document(buffer_id) {
            None => Receipt::Failed(anyhow::anyhow!("document {buffer_id} is no longer open")),
            Some(buffer) if buffer.document_version() != version => Receipt::Conflict,
            Some(_) => Self::execute_mutation(session, request),
        };
        if let Receipt::Saved { version }
        | Receipt::Staging { version, .. }
        | Receipt::StageFailed { version, .. } = &result
            && let Some(known) = connection.subscribed_documents.get_mut(&buffer_id)
        {
            known.version = *version;
        }
        if matches!(result, Receipt::Applied { .. } | Receipt::Conflict)
            && let Some(buffer) = session.document(buffer_id)
        {
            connection
                .subscribed_documents
                .insert(buffer_id, DocumentState::from_buffer(buffer));
        }
        let event = if matches!(result, Receipt::Staging { .. }) {
            None
        } else {
            Some(result.event(buffer_id, sequence, session))
        };
        documents.insert(
            buffer_id,
            DocumentReceipt {
                sequence,
                request_hash,
                outcome: result,
            },
        );
        if let Some(event) = event {
            connection.send_document(event)?;
        }
        Ok(())
    }

    fn read_document(
        &mut self,
        session: &mut Session,
        connection: &mut Connection,
        buffer_id: u64,
    ) -> Result<()> {
        self.prune(session);
        let event = if let Some(snapshot) = connection.subscribe_document(session, buffer_id) {
            DocumentEvent::Snapshot(snapshot)
        } else {
            DocumentEvent::Failed {
                buffer_id,
                sequence: 0,
                error: zess_error::ErrorReport::message(format!(
                    "document {buffer_id} is no longer open"
                )),
            }
        };
        connection.send_document(event)
    }

    fn execute_mutation(session: &mut Session, request: DocumentRequest) -> Receipt {
        let outcome = match request {
            DocumentRequest::Edit {
                buffer_id,
                changes,
                origin,
                ..
            } => session
                .edit_document(buffer_id, &changes, origin.as_ref())
                .map(|(version, modified)| Receipt::Applied { version, modified }),
            DocumentRequest::History {
                buffer_id, action, ..
            } => session
                .change_document_history(buffer_id, &action)
                .map(|(version, modified)| Receipt::Applied { version, modified }),
            DocumentRequest::Save {
                buffer_id,
                version,
                path,
                ..
            } => session
                .save_document(buffer_id, version, path.as_deref())
                .map(|version| Receipt::Saved { version }),
            DocumentRequest::Stage {
                buffer_id, request, ..
            } => session.save_stage_document(buffer_id).map(|version| {
                match session.start_document_stage(buffer_id, request) {
                    Ok(task) => Receipt::Staging { version, task },
                    Err(error) => Receipt::StageFailed { version, error },
                }
            }),
            DocumentRequest::Read { .. } | DocumentRequest::Chunk { .. } => {
                unreachable!("only an admitted mutation can change a document")
            }
        };
        outcome.unwrap_or_else(Receipt::Failed)
    }
}
