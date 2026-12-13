use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result, anyhow};
use zess_git::{
    GitWorktreeSnapshot,
    ignore::IgnoreRequest,
    mutation::{FileMutation, FileMutationRequest, RemoteCommand},
};

use crate::jobs::{Cancellation, MutationCommand};

pub struct GitWrite<T> {
    pub value: T,
    pub git_worktree: Result<GitWorktreeSnapshot>,
    pub index_paths: Vec<String>,
}

enum GitCommand {
    Remote(RemoteCommand),
    Commit { endpoint: PathBuf },
}

pub struct GitCommandTask {
    result: std::sync::mpsc::Receiver<Result<GitWrite<String>>>,
    commit_message_path: Arc<OnceLock<PathBuf>>,
}

impl GitCommandTask {
    pub fn commit_message_path(&self) -> Option<&Path> {
        self.commit_message_path.get().map(PathBuf::as_path)
    }

    pub fn poll(&self) -> Option<Result<GitWrite<String>>> {
        match self.result.try_recv() {
            Ok(result) => Some(result),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(error @ std::sync::mpsc::TryRecvError::Disconnected) => {
                Some(Err(anyhow!(error).context("Git command worker stopped")))
            }
        }
    }
}

/// Submitted mutations finish once, independently of view and query lifetimes.
pub struct FileMutationTask {
    state: MutationState,
    command: MutationCommand,
}

enum MutationState {
    Pending(std::sync::mpsc::Receiver<Result<GitWrite<()>>>),
    Ready(Result<GitWrite<()>>),
}

impl FileMutationTask {
    pub fn command(&self) -> Option<String> {
        self.command.current()
    }

    pub fn poll(&mut self) -> Option<&Result<GitWrite<()>>> {
        if let MutationState::Pending(receiver) = &self.state {
            let result = match receiver.try_recv() {
                Ok(result) => result,
                Err(std::sync::mpsc::TryRecvError::Empty) => return None,
                Err(error @ std::sync::mpsc::TryRecvError::Disconnected) => {
                    Err(anyhow!(error).context("Git file worker stopped"))
                }
            };
            self.state = MutationState::Ready(result);
        }
        match &self.state {
            MutationState::Ready(result) => Some(result),
            MutationState::Pending(_) => unreachable!(),
        }
    }
}

impl crate::NativeServices {
    pub fn start_git_remote(&self, command: RemoteCommand) -> Result<GitCommandTask> {
        self.start_git_command(GitCommand::Remote(command))
    }

    pub fn start_git_commit(&self, endpoint: &Path) -> Result<GitCommandTask> {
        self.start_git_command(GitCommand::Commit {
            endpoint: endpoint.to_owned(),
        })
    }

    fn start_git_command(&self, command: GitCommand) -> Result<GitCommandTask> {
        let workspace = self.workspace.clone();
        let (sender, result) = std::sync::mpsc::channel();
        let commit_message_path = Arc::new(OnceLock::new());
        let message_path = commit_message_path.clone();
        std::thread::Builder::new()
            .name("zess-git-command".into())
            .spawn(move || {
                let execution = Cancellation::new(workspace.processes.clone());
                let outcome = workspace.write_git(&execution, None, |repository| match command {
                    GitCommand::Remote(command) => {
                        repository.run_remote_command(&command, &execution)
                    }
                    GitCommand::Commit { endpoint } => repository.commit(
                        &std::env::current_exe().context("locate Git editor executable")?,
                        &endpoint,
                        |path| {
                            message_path
                                .set(path)
                                .expect("each Git commit worker publishes its message path once");
                        },
                        &execution,
                    ),
                });
                let _ = sender.send(outcome);
            })
            .context("cannot start Git command worker")?;
        Ok(GitCommandTask {
            result,
            commit_message_path,
        })
    }

    pub fn start_ignore(&self, request: IgnoreRequest) -> Result<FileMutationTask> {
        let workspace = self.workspace.clone();
        let (sender, result) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("zess-git-ignore".into())
            .spawn(move || {
                let execution = Cancellation::new(workspace.processes.clone());
                let outcome = workspace.write_git(&execution, None, |repository| {
                    repository.ignore_paths(&request, &execution)
                });
                let _ = sender.send(outcome);
            })
            .context("cannot start Git ignore worker")?;
        Ok(FileMutationTask {
            state: MutationState::Pending(result),
            command: MutationCommand::default(),
        })
    }

    pub fn start_file_mutation(&self, request: FileMutationRequest) -> Result<FileMutationTask> {
        let workspace = self.workspace.clone();
        let command = MutationCommand::default();
        let execution =
            Cancellation::new(workspace.processes.clone()).track_mutation(command.clone());
        let (sender, result) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("zess-git-files".into())
            .spawn(move || {
                let affected = (request.operation != FileMutation::Discard).then(|| {
                    request
                        .entries
                        .iter()
                        .flat_map(|entry| {
                            std::iter::once(entry.path.as_str())
                                .chain(request.operation.affected_original_path(entry))
                        })
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                });
                let outcome = workspace.write_git(&execution, affected.as_deref(), |repository| {
                    repository.mutate_files(&request, &execution)
                });
                let _ = sender.send(outcome);
            })
            .context("cannot start Git file worker")?;
        Ok(FileMutationTask {
            state: MutationState::Pending(result),
            command,
        })
    }
}
