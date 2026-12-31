use anyhow::{Result, ensure};
use zess_git::mutation::GitCommand;
use zess_plugin::ConfirmableAction;
use zess_protocol::{CommandOutcome, SessionStatus};

use super::{Prompt, PromptKind, PromptTarget, Session, resources::FileSave};

pub(super) enum PendingCommand {
    Git {
        command: GitCommand,
        argument: String,
    },
    SaveFiles(FileSave),
}

impl PendingCommand {
    pub(super) const fn kind(&self) -> &'static str {
        match self {
            Self::Git {
                command: GitCommand::Remote(_),
                ..
            } => "git_push",
            Self::Git {
                command: GitCommand::Commit(_),
                ..
            } => "git_amend",
            Self::SaveFiles(_) => "files_delete",
        }
    }

    pub(super) fn question(&self) -> String {
        match self {
            Self::Git { argument, .. } => format!("Run git {argument}?"),
            Self::SaveFiles(save) => save.question(),
        }
    }

    pub(super) const fn cancelled(&self) -> &'static str {
        match self {
            Self::Git {
                command: GitCommand::Remote(_),
                ..
            } => "Git push cancelled",
            Self::Git {
                command: GitCommand::Commit(_),
                ..
            } => "Git amend cancelled",
            Self::SaveFiles(_) => "File save cancelled",
        }
    }
}

impl Session {
    pub(super) fn requires_confirmation(&self, action: ConfirmableAction) -> bool {
        self.scripts
            .as_ref()
            .map_or(action.default_confirm, |runtime| {
                runtime.requires_confirmation(action)
            })
    }

    pub(super) fn confirm_command(&mut self, command: PendingCommand) -> Result<()> {
        ensure!(
            self.client_state.prompt.is_none()
                && !self.prompts().any(Prompt::is_command_confirmation),
            "another prompt is active"
        );
        let view = self.client_state.focus;
        let operation_id = self.client_state.current_operation.clone();
        self.open_prompt(Prompt {
            kind: PromptKind::Confirm {
                command,
                operation_id,
            },
            target: PromptTarget {
                view,
                buffer: self.client_state.views[&view].location.buffer,
            },
            text: String::new(),
            cursor: 0,
            completion: None,
            error: None,
        })?;
        if let Some(id) = &self.client_state.current_operation {
            self.client_state.pending_operations.insert(id.clone());
        }
        Ok(())
    }

    pub(super) fn submit_confirmation(
        &mut self,
        command: PendingCommand,
        operation_id: Option<String>,
    ) {
        match command {
            PendingCommand::Git { command, argument } => {
                if let Err(error) =
                    self.launch_git_command(command, &argument, operation_id.clone())
                {
                    self.finish_command_status(operation_id, SessionStatus::from_error(&error));
                }
            }
            PendingCommand::SaveFiles(save) => {
                let result = self.apply_file_save(save);
                if let Some(id) = operation_id {
                    let outcome = result.unwrap_or_else(|error| CommandOutcome::Failed {
                        error: zess_error::ErrorReport::capture(&error),
                    });
                    self.finish_operation(id, outcome);
                } else if let Err(error) = result {
                    self.client_state.status = SessionStatus::from_error(&error);
                }
            }
        }
    }

    pub(super) fn finish_command_status(
        &mut self,
        operation_id: Option<String>,
        status: SessionStatus,
    ) {
        if let Some(id) = operation_id {
            self.finish_operation(id, CommandOutcome::from_status(status));
        } else {
            self.client_state.status = status;
        }
    }

    pub(crate) fn cancel_command_confirmation(&mut self) {
        let state = &mut self.client_state;
        let prompt = state
            .prompt
            .take_if(|prompt| prompt.is_command_confirmation())
            .or_else(|| {
                state
                    .help
                    .as_mut()?
                    .suspended
                    .take_if(|prompt| prompt.is_command_confirmation())
            });
        if let Some(prompt) = prompt {
            self.restore_prompt(&prompt);
        }
    }
}
