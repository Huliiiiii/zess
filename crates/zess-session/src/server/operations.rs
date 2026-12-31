use std::collections::{BTreeMap, HashMap};

use anyhow::Result;
use zess_protocol::{
    CommandAction, CommandOutcome, OperationResult, RequestId, ServerInstanceId, ServerMessage,
};

use super::{Connection, terminals::Terminal};
use crate::Session;

#[cfg(all(test, unix))]
mod tests;

struct Operation {
    action: CommandAction,
    completed: Option<OperationCompletion>,
}

impl Operation {
    fn result(&self) -> OperationResult {
        self.completed
            .as_ref()
            .map_or(OperationResult::Pending, |completion| {
                OperationResult::Completed {
                    outcome: completion.outcome.clone(),
                    state_revision: completion.state_revision,
                }
            })
    }

    fn fullscreen_document(&self) -> Option<u64> {
        let completion = self.completed.as_ref()?;
        match &completion.outcome {
            CommandOutcome::PageApplied {
                document: Some(document),
                ..
            } if document.fullscreen => Some(document.buffer_id),
            _ => None,
        }
    }
}

struct OperationCompletion {
    outcome: CommandOutcome,
    state_revision: u64,
    sequence: u64,
}

#[derive(Default)]
struct ClientOperations {
    last_started: u64,
    last_completed: u64,
    unacknowledged: BTreeMap<RequestId, Operation>,
}

#[derive(Default)]
pub(super) struct OperationTable {
    clients: HashMap<String, ClientOperations>,
}

impl OperationTable {
    pub(super) fn blocks_restart(
        &self,
        client: Option<&str>,
        target: zess_plugin::RestartTarget,
    ) -> bool {
        self.clients.iter().any(|(owner, operations)| {
            if Some(owner.as_str()) == client {
                !operations.unacknowledged.is_empty()
            } else {
                target == zess_plugin::RestartTarget::Session
                    && operations
                        .unacknowledged
                        .values()
                        .any(|op| op.completed.is_none())
            }
        })
    }

    pub(super) fn reset_client(&mut self, client: &str) {
        self.clients.remove(client);
    }

    pub(super) fn execute(
        &mut self,
        client: &str,
        request_id: RequestId,
        action: CommandAction,
        session: &mut Session,
        terminal: &mut Terminal,
        exit_policy: zess_plugin::OnClientExit,
    ) -> (OperationResult, Option<ServerMessage>) {
        let published = &mut terminal.published;
        let operations = self.clients.entry(client.to_owned()).or_default();
        if let Some(operation) = operations.unacknowledged.get(&request_id) {
            return (
                if operation.action == action {
                    operation.result()
                } else {
                    OperationResult::Completed {
                        outcome: CommandOutcome::Failed {
                            error: zess_error::ErrorReport::message(
                                "request ID already belongs to another command",
                            ),
                        },
                        state_revision: published.revision,
                    }
                },
                None,
            );
        }
        // Acknowledged operations can be dropped because new requests arrive in
        // order. Gaps are allowed when the client discards an unsent request.
        if request_id.0 <= operations.last_started {
            return (OperationResult::Unknown, None);
        }
        operations.last_started = request_id.0;
        let token = format!("{client}:{}", request_id.0);
        let outcome = session.begin_client_operation(&token, &action, exit_policy);
        // Only a forced exit can succeed with an unfinished page editor.
        if matches!(
            action,
            CommandAction::ClientExit { .. } | CommandAction::ForceClientExit { .. }
        ) && matches!(outcome, Some(CommandOutcome::Applied))
            && session.finish_page_editor(client)
        {
            terminal
                .workspace_view
                .as_mut()
                .expect("a deferred page editor belongs to a saved workspace")
                .draft = None;
        }
        let delta = published.refresh(session);
        let operation = Operation {
            action,
            completed: outcome.map(|outcome| {
                operations.last_completed += 1;
                OperationCompletion {
                    outcome,
                    state_revision: published.revision,
                    sequence: operations.last_completed,
                }
            }),
        };
        let result = operation.result();
        operations.unacknowledged.insert(request_id, operation);
        (result, delta)
    }

    pub(super) fn complete<'token>(
        &mut self,
        token: &'token str,
        outcome: CommandOutcome,
        revision: u64,
    ) -> Option<(&'token str, RequestId, OperationResult)> {
        let (client, request_id) = token.rsplit_once(':')?;
        let request_id = RequestId(request_id.parse().ok()?);
        let operations = self.clients.get_mut(client)?;
        let operation = operations.unacknowledged.get_mut(&request_id)?;
        if operation.completed.is_some() {
            return None;
        }
        operations.last_completed += 1;
        operation.completed = Some(OperationCompletion {
            outcome,
            state_revision: revision,
            sequence: operations.last_completed,
        });
        Some((client, request_id, operation.result()))
    }

    pub(super) fn result(&self, client: &str, request_id: RequestId) -> OperationResult {
        self.clients
            .get(client)
            .and_then(|operations| operations.unacknowledged.get(&request_id))
            .map_or(OperationResult::Unknown, Operation::result)
    }

    pub(super) fn acknowledge(&mut self, client: &str, request_id: RequestId) -> Option<u64> {
        let operations = self.clients.get_mut(client)?;
        operations
            .unacknowledged
            .get(&request_id)?
            .completed
            .as_ref()?;
        operations
            .unacknowledged
            .remove(&request_id)?
            .fullscreen_document()
    }

    pub(super) fn retains_page_document(&self, buffer_id: u64) -> bool {
        self.clients.values().any(|operations| {
            operations
                .unacknowledged
                .values()
                .any(|operation| operation.fullscreen_document() == Some(buffer_id))
        })
    }

    pub(super) fn resend(
        &self,
        client: &str,
        instance: &ServerInstanceId,
        connection: &mut Connection,
    ) -> Result<()> {
        if let Some(operations) = self.clients.get(client) {
            let mut replay = operations.unacknowledged.iter().collect::<Vec<_>>();
            replay.sort_by_key(|(request_id, operation)| {
                (
                    operation
                        .completed
                        .as_ref()
                        .map_or(u64::MAX, |completion| completion.sequence),
                    **request_id,
                )
            });
            for (&request_id, operation) in replay {
                connection.send(&ServerMessage::CommandResult {
                    request_id,
                    server_instance: instance.clone(),
                    result: operation.result(),
                })?;
            }
        }
        Ok(())
    }
}
