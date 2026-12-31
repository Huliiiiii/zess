use std::io::Write;

use anyhow::{Context, Result, ensure};
use zess_git::mutation::{CommitCommand, GitCommand};
use zess_ipc::{Stream, TemporaryListener};
use zess_plugin::BufferId;
use zess_plugins::builtin::{GIT_AMEND_NO_EDIT, GIT_PUSH};
use zess_protocol::{ClientAction, ClientActionKind, SessionStatus};

use super::{ClientState, Prompt, Session, confirmation::PendingCommand};

enum CommitEditor {
    NoEdit,
    Waiting(TemporaryListener),
    Editing { buffer: BufferId, stream: Stream },
    Cancelled,
    Accepted,
    Failed(anyhow::Error),
}

pub(super) struct PendingGitCommand {
    operation_id: Option<String>,
    task: zess_services::GitCommandTask,
    editor: Option<CommitEditor>,
    pub(super) message: String,
}

impl ClientState {
    pub(super) fn commit_message_buffer(&self) -> Option<BufferId> {
        match self.git_command.as_ref()?.editor {
            Some(CommitEditor::Editing { buffer, .. }) => Some(buffer),
            _ => None,
        }
    }
}

impl Session {
    pub(super) fn start_git_command(&mut self, argument: &str) -> Result<()> {
        ensure!(
            self.client_state.git_command.is_none()
                && !self.prompts().any(Prompt::is_command_confirmation),
            "a Git command is already pending"
        );
        let command = argument.parse::<GitCommand>()?;
        let action = match &command {
            GitCommand::Remote(remote) if remote.is_push() => Some(GIT_PUSH),
            GitCommand::Commit(CommitCommand::AmendNoEdit) => Some(GIT_AMEND_NO_EDIT),
            _ => None,
        };
        if let Some(action) = action
            && self.requires_confirmation(action)
        {
            return self.confirm_command(PendingCommand::Git {
                command,
                argument: argument.split_whitespace().collect::<Vec<_>>().join(" "),
            });
        }
        self.launch_git_command(
            command,
            argument,
            self.client_state.current_operation.clone(),
        )?;
        if let Some(id) = &self.client_state.current_operation {
            self.client_state.pending_operations.insert(id.clone());
        }
        Ok(())
    }

    pub(super) fn launch_git_command(
        &mut self,
        command: GitCommand,
        argument: &str,
        operation_id: Option<String>,
    ) -> Result<()> {
        let (command, editor) = match command {
            GitCommand::Remote(remote) => (GitCommand::Remote(remote), None),
            GitCommand::Commit(commit) => {
                ensure!(
                    !self.parked_clients.values().any(|client| client
                        .git_command
                        .as_ref()
                        .is_some_and(|pending| pending.editor.is_some())),
                    "another client is already committing in this workspace"
                );
                let (commit, editor) = match commit {
                    CommitCommand::AmendNoEdit => {
                        (CommitCommand::AmendNoEdit, CommitEditor::NoEdit)
                    }
                    CommitCommand::Edit { amend, .. } => {
                        let listener = TemporaryListener::bind()?;
                        let commit = CommitCommand::Edit {
                            amend,
                            editor: listener.endpoint().as_path().to_owned(),
                        };
                        (commit, CommitEditor::Waiting(listener))
                    }
                };
                (GitCommand::Commit(commit), Some(editor))
            }
        };
        let task = self.services.borrow().start_git_command(command)?;
        self.client_state.git_command = Some(PendingGitCommand {
            operation_id,
            task,
            editor,
            message: format!("Running git {argument}"),
        });
        Ok(())
    }

    fn open_commit_editor(
        &mut self,
        task: &zess_services::GitCommandTask,
        listener: &TemporaryListener,
    ) -> Result<Option<CommitEditor>> {
        let Some(stream) = listener.try_accept()? else {
            return Ok(None);
        };
        // The helper connects only after checking Git's argument. The IPC peer
        // cannot choose which file the session opens outside the workspace.
        let path = task
            .commit_message_path()
            .context("Git did not provide a commit message path")?;
        let buffer = self.open_file_buffer(path)?;
        self.client_state
            .resources
            .fullscreen_documents
            .insert(buffer);
        let id = self.id();
        self.client_state.client_actions.push(ClientAction {
            id,
            kind: ClientActionKind::OpenFileLayer { buffer_id: buffer },
        });
        Ok(Some(CommitEditor::Editing { buffer, stream }))
    }

    pub(super) fn finish_file_layer(&mut self, buffer: BufferId, force: bool) -> Result<()> {
        let commit = self.client_state.commit_message_buffer() == Some(buffer);
        self.close_page_document(buffer, force)?;
        if commit {
            let pending = self
                .client_state
                .git_command
                .as_mut()
                .expect("a commit message belongs to a pending Git command");
            if let Some(CommitEditor::Editing { mut stream, .. }) = pending.editor.take() {
                pending.editor = Some(if force {
                    CommitEditor::Cancelled
                } else {
                    CommitEditor::Accepted
                });
                stream.write_all(&[u8::from(!force)])?;
            }
        }
        Ok(())
    }

    pub(crate) fn cancel_commit_editor(&mut self) {
        let Some(pending) = self.client_state.git_command.as_mut() else {
            return;
        };
        match &pending.editor {
            Some(CommitEditor::Waiting(_)) => pending.editor = Some(CommitEditor::Cancelled),
            Some(CommitEditor::Editing { buffer, .. }) => {
                let buffer = *buffer;
                pending.editor = Some(CommitEditor::Cancelled);
                self.release_commit_message(buffer);
            }
            _ => {}
        }
    }

    fn release_commit_message(&mut self, buffer: BufferId) {
        self.client_state.client_actions.retain(|action| !matches!(action.kind, ClientActionKind::OpenFileLayer { buffer_id } if buffer_id == buffer));
        if self
            .document(buffer)
            .is_some_and(zess_text::TextBuffer::modified)
        {
            self.client_state
                .resources
                .fullscreen_documents
                .remove(&buffer);
            self.register_workspace_buffer(buffer);
        } else {
            let _ = self.close_page_document(buffer, false);
        }
    }

    pub(super) fn poll_git_command(&mut self) -> bool {
        let Some(mut pending) = self.client_state.git_command.take() else {
            return false;
        };
        let Some(result) = pending.task.poll() else {
            let mut changed = false;
            if let Some(CommitEditor::Waiting(listener)) = &pending.editor {
                match self.open_commit_editor(&pending.task, listener) {
                    Ok(None) => {}
                    Ok(Some(editor)) => {
                        pending.editor = Some(editor);
                        changed = true;
                    }
                    Err(error) => pending.editor = Some(CommitEditor::Failed(error)),
                }
            }
            self.client_state.git_command = Some(pending);
            return changed;
        };
        if let Some(CommitEditor::Editing { buffer, .. }) = pending.editor {
            self.release_commit_message(buffer);
        }
        let status = match result {
            Ok(write) => {
                let mut status = SessionStatus::from(write.value);
                if let Err(error) = write.git_worktree.and_then(|mut snapshot| {
                    self.services
                        .borrow_mut()
                        .observe_git_write(&mut snapshot, None)
                }) {
                    status.errors.push(zess_error::ErrorReport::capture(
                        &error.context("refresh Git status after command"),
                    ));
                }
                status
            }
            Err(error) => match pending.editor {
                Some(CommitEditor::Cancelled) => SessionStatus::from("Git commit cancelled"),
                Some(CommitEditor::Failed(reason)) => SessionStatus::from_error(&reason),
                _ => SessionStatus::from_error(&error),
            },
        };
        self.finish_command_status(pending.operation_id, status);
        true
    }
}
