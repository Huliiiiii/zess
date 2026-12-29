use std::{ops::RangeInclusive, path::PathBuf};

use anyhow::{Context, Result, anyhow};
use zess_git::{IndexIdentity, IndexSnapshot, PatchRequest};

use crate::{
    GitWrite,
    jobs::{Cancellation, MutationCommand},
};

/// A single index mutation runs away from the session's input/render thread.
/// Once submitted it completes even if the preview is subsequently closed.
pub struct PatchTask {
    result: std::sync::mpsc::Receiver<Result<GitWrite<()>>>,
    command: MutationCommand,
}

impl PatchTask {
    pub fn command(&self) -> Option<String> {
        self.command.current()
    }

    pub fn poll(&self) -> Option<Result<GitWrite<()>>> {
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
    result: std::sync::mpsc::Receiver<Result<GitWrite<IndexSnapshot>>>,
}

impl DocumentStageTask {
    pub fn poll(&self) -> Option<Result<GitWrite<IndexSnapshot>>> {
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
        affected: Option<Vec<String>>,
        run: impl FnOnce(&crate::Workspace, &zess_git::Repository, &Cancellation) -> Result<()>
        + Send
        + 'static,
    ) -> Result<PatchTask> {
        let workspace = self.workspace.clone();
        let command = MutationCommand::default();
        let execution =
            Cancellation::new(workspace.processes.clone()).track_mutation(command.clone());
        let (sender, result) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("zess-git-patch".into())
            .spawn(move || {
                let result = workspace.write_git(&execution, affected.as_deref(), |repository| {
                    run(&workspace, repository, &execution)
                });
                let _ = sender.send(result);
            })
            .context("cannot start Git patch worker")?;
        Ok(PatchTask { result, command })
    }

    pub fn start_patch(&self, request: PatchRequest) -> Result<PatchTask> {
        let affected = std::iter::once(request.path.clone())
            .chain(request.original_path.clone())
            .collect();
        self.start_patch_worker(Some(affected), move |_, repository, execution| {
            repository.apply_patch(&request, execution)
        })
    }

    pub fn start_project_changes(
        &self,
        affected: Vec<String>,
        changes: Vec<zess_git::ProjectEdit>,
    ) -> Result<PatchTask> {
        self.start_patch_worker(Some(affected), move |_, repository, execution| {
            repository.apply_project_changes(&changes, execution)
        })
    }

    pub fn start_worktree_deletion(
        &self,
        relative: PathBuf,
        index: IndexIdentity,
    ) -> Result<PatchTask> {
        let relative_path = relative
            .to_str()
            .context("Git comparison path is not UTF-8")?;
        let affected = vec![zess_platform::slash_separated_path(relative_path)];
        self.start_patch_worker(Some(affected), move |workspace, repository, execution| {
            let path = workspace
                .filesystem
                .workspace_path(&workspace.root, &relative)?;
            repository.stage_worktree_deletion(&path, &index, execution)
        })
    }

    pub fn start_restore_worktree_deletion(
        &self,
        relative: PathBuf,
        index: IndexIdentity,
    ) -> Result<PatchTask> {
        self.start_patch_worker(None, move |workspace, repository, execution| {
            let path = workspace
                .filesystem
                .workspace_path(&workspace.root, &relative)?;
            repository.restore_worktree_deletion(&path, &index, execution)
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
                let outcome = workspace.validate_index_document(&path).and_then(|()| {
                    let relative = path
                        .strip_prefix(&workspace.root)?
                        .to_str()
                        .context("Git comparison path is not UTF-8")?;
                    let mut affected = vec![zess_platform::slash_separated_path(relative)];
                    if let Some(original) = index.rename_from() {
                        affected.push(original.to_owned());
                    }
                    workspace.write_git_with_status(
                        &execution,
                        Some(&affected),
                        |repository| {
                            repository
                                .write_document_index(&path, &contents, index, &lines, &execution)
                        },
                        |repository, written, status| {
                            written.snapshot(repository, status, &execution)
                        },
                    )
                });
                let _ = sender.send(outcome);
            })
            .context("cannot start Git staging worker")?;
        Ok(DocumentStageTask { result })
    }
}
