use std::{ops::RangeInclusive, path::PathBuf};

use anyhow::{Context, Result, anyhow};
use zess_git::{IndexIdentity, IndexSnapshot, PatchRequest};

use crate::jobs::{Cancellation, MutationCommand};

/// A single index mutation runs away from the session's input/render thread.
/// Once submitted it completes even if the preview is subsequently closed.
pub struct PatchTask {
    result: std::sync::mpsc::Receiver<Result<()>>,
    command: MutationCommand,
}

impl PatchTask {
    pub fn command(&self) -> Option<String> {
        self.command.current()
    }

    pub fn poll(&self) -> Option<Result<()>> {
        match self.result.try_recv() {
            Ok(result) => Some(result),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(error @ std::sync::mpsc::TryRecvError::Disconnected) => {
                Some(Err(anyhow!(error).context("Git patch worker stopped")))
            }
        }
    }
}

pub struct DocumentStageTask {
    result: std::sync::mpsc::Receiver<Result<IndexSnapshot>>,
}

impl DocumentStageTask {
    pub fn poll(&self) -> Option<Result<IndexSnapshot>> {
        match self.result.try_recv() {
            Ok(result) => Some(result),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(error @ std::sync::mpsc::TryRecvError::Disconnected) => {
                Some(Err(anyhow!(error).context("Git staging worker stopped")))
            }
        }
    }
}

impl crate::NativeServices {
    fn start_patch_worker(
        &self,
        run: impl FnOnce(&crate::Workspace, &Cancellation) -> Result<()> + Send + 'static,
    ) -> Result<PatchTask> {
        let workspace = self.workspace.clone();
        let command = MutationCommand::default();
        let execution =
            Cancellation::new(workspace.processes.clone()).track_mutation(command.clone());
        let (sender, result) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("zess-git-patch".into())
            .spawn(move || {
                let _ = sender.send(run(&workspace, &execution));
            })
            .context("cannot start Git patch worker")?;
        Ok(PatchTask { result, command })
    }

    pub fn start_patch(&self, request: PatchRequest) -> Result<PatchTask> {
        self.start_patch_worker(move |workspace, execution| {
            workspace.repository()?.apply_patch(request, execution)
        })
    }

    pub fn start_worktree_deletion(
        &self,
        relative: PathBuf,
        index: IndexIdentity,
    ) -> Result<PatchTask> {
        self.start_patch_worker(move |workspace, execution| {
            let path = workspace
                .filesystem
                .workspace_path(&workspace.root, &relative)?;
            workspace
                .repository()?
                .stage_worktree_deletion(&path, index, execution)
        })
    }

    pub fn start_restore_worktree_deletion(
        &self,
        relative: PathBuf,
        index: IndexIdentity,
    ) -> Result<PatchTask> {
        self.start_patch_worker(move |workspace, execution| {
            let path = workspace
                .filesystem
                .workspace_path(&workspace.root, &relative)?;
            workspace
                .repository()?
                .restore_worktree_deletion(&path, index, execution)
        })
    }

    pub fn start_document_stage(
        &self,
        path: PathBuf,
        contents: String,
        index: IndexIdentity,
        lines: Vec<RangeInclusive<usize>>,
    ) -> Result<DocumentStageTask> {
        let workspace = self.workspace.clone();
        let execution = Cancellation::new(workspace.processes.clone());
        let (sender, result) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("zess-git-stage-document".into())
            .spawn(move || {
                let outcome = workspace
                    .validate_index_document(&path)
                    .and_then(|()| workspace.repository())
                    .and_then(|repository| {
                        repository.stage_document_lines(&path, &contents, index, &lines, &execution)
                    });
                let _ = sender.send(outcome);
            })
            .context("cannot start Git staging worker")?;
        Ok(DocumentStageTask { result })
    }
}
