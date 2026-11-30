use anyhow::Result;
use zess_git::PatchRequest;

use crate::jobs::{Cancellation, MutationCommand};

/// A single index mutation runs away from the session's input/render thread.
/// Once submitted it completes even if the preview is subsequently closed.
pub struct PatchTask {
    result: std::sync::mpsc::Receiver<Result<(), String>>,
    command: MutationCommand,
}

impl PatchTask {
    pub fn command(&self) -> Option<String> {
        self.command.current()
    }

    pub fn poll(&self) -> Option<Result<(), String>> {
        match self.result.try_recv() {
            Ok(result) => Some(result),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Some(Err("Git patch worker stopped".into()))
            }
        }
    }
}

impl crate::NativeServices {
    pub fn start_patch(&self, request: PatchRequest) -> Result<PatchTask> {
        let workspace = self.workspace.clone();
        let command = MutationCommand::default();
        let execution =
            Cancellation::new(workspace.processes.clone()).track_mutation(command.clone());
        let (sender, result) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("zess-git-patch".into())
            .spawn(move || {
                let outcome = workspace
                    .repository()
                    .and_then(|repository| repository.apply_patch(request, &execution))
                    .map_err(|error| format!("{error:#}"));
                let _ = sender.send(outcome);
            })?;
        Ok(PatchTask { result, command })
    }
}
