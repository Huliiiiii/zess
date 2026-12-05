use anyhow::{Context, Result, anyhow};
use zess_git::{ignore::IgnoreRequest, mutation::FileMutationRequest};

use crate::jobs::{Cancellation, MutationCommand};

/// Submitted mutations finish once, independently of view and query lifetimes.
pub struct FileMutationTask {
    state: MutationState,
    command: MutationCommand,
}

enum MutationState {
    Pending(std::sync::mpsc::Receiver<Result<()>>),
    Ready(Result<()>),
}

impl FileMutationTask {
    pub fn command(&self) -> Option<String> {
        self.command.current()
    }

    pub fn poll(&mut self) -> Option<&Result<()>> {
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
    pub fn start_ignore(&self, request: IgnoreRequest) -> Result<FileMutationTask> {
        let workspace = self.workspace.clone();
        let (sender, result) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("zess-git-ignore".into())
            .spawn(move || {
                let outcome = workspace.repository().and_then(|repository| {
                    repository
                        .ignore_paths(request, &Cancellation::new(workspace.processes.clone()))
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
                let outcome = workspace
                    .repository()
                    .and_then(|repository| repository.mutate_files(request, &execution));
                let _ = sender.send(outcome);
            })
            .context("cannot start Git file worker")?;
        Ok(FileMutationTask {
            state: MutationState::Pending(result),
            command,
        })
    }
}
