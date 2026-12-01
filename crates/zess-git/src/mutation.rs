use std::{
    collections::BTreeSet,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use zess_platform::ProcessSpec;

use anyhow::{Context, Result, bail, ensure};

use crate::{
    DiffSide, Execution, GitEntry, Repository, SkippedGitEntry, StagingStatus, SubmoduleStatus,
    validate_relative,
};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, PartialEq)]
pub enum FileMutation {
    Stage,
    Unstage,
    Discard,
}

pub struct FileMutationRequest {
    pub operation: FileMutation,
    pub entries: Vec<GitEntry>,
}

fn related_git_paths(left: &[u8], right: &[u8]) -> bool {
    let left = left.strip_suffix(b"/").unwrap_or(left);
    let right = right.strip_suffix(b"/").unwrap_or(right);
    let includes = |parent: &[u8], path: &[u8]| {
        path.strip_prefix(parent)
            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with(b"/"))
    };
    includes(left, right) || includes(right, left)
}

impl Repository {
    fn ensure_discard_preserves_worktree_paths(&self, relative: &str) -> Result<()> {
        for (depth, path) in Path::new(relative)
            .ancestors()
            .take_while(|path| !path.as_os_str().is_empty())
            .enumerate()
        {
            let absolute = self.root.join(path);
            let metadata = match self.file_system.symlink_metadata(&absolute) {
                Ok(metadata) => metadata,
                Err(error)
                    if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
                {
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            let preserves_paths = if depth == 0 {
                !metadata.is_dir() || self.file_system.read_dir(&absolute)?.is_empty()
            } else {
                metadata.is_dir()
            };
            ensure!(
                preserves_paths,
                "Cannot discard {relative}: restoring it would replace other worktree paths"
            );
        }
        Ok(())
    }

    fn file_mutation_path(&self, relative: &str) -> Result<PathBuf> {
        validate_relative(relative)?;
        let path = Path::new(relative);
        let parent = path.parent().context("Git file must have a parent path")?;
        self.path(parent.to_str().context("Git path is not UTF-8")?)?;
        Ok(self.root.join(path))
    }

    // Mutation commands must preserve configured clean/smudge/process filters;
    // Repository::git_command deliberately disables them for read-only diffs.
    fn file_mutation_command(&self, args: &[&str]) -> ProcessSpec {
        let mut command = ProcessSpec::new("git");
        command
            .args([
                "--no-pager",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.untrackedCache=false",
            ])
            .args(args)
            .current_dir(&self.root)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0");
        command
    }

    fn mutate_paths(
        &self,
        operation: &[&str],
        paths: &BTreeSet<String>,
        execution: &impl Execution,
    ) -> Result<()> {
        let mut args = vec!["--literal-pathspecs"];
        args.extend_from_slice(operation);
        args.extend(["--pathspec-from-file=-", "--pathspec-file-nul"]);
        let command = self.file_mutation_command(&args);
        let input = paths
            .iter()
            .flat_map(|path| path.bytes().chain([0]))
            .collect::<Vec<_>>();
        let output = execution.output_mutation(&command, &input)?;
        if !output.status.success() {
            bail!(
                "git {}: {}",
                operation.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(())
    }
}

enum IndexMutation {
    Stage,
    Unstage,
}

enum FileMutationPlan {
    Index {
        operation: IndexMutation,
        paths: BTreeSet<String>,
    },
    Discard {
        restore: BTreeSet<String>,
        delete: Vec<PathBuf>,
    },
}

impl FileMutationPlan {
    fn index(
        operation: IndexMutation,
        selected: Vec<&GitEntry>,
        current: &[GitEntry],
        skipped: Vec<SkippedGitEntry>,
    ) -> Result<Self> {
        let mut paths = BTreeSet::new();
        for entry in selected {
            paths.insert(entry.path.clone());
            let renamed = match operation {
                IndexMutation::Stage => entry.worktree == "R",
                IndexMutation::Unstage => entry.index == "R",
            };
            if renamed && let Some(original) = &entry.original_path {
                validate_relative(original)?;
                paths.insert(original.clone());
            }
        }
        for entry in current {
            let (side, renamed) = match operation {
                IndexMutation::Stage => (DiffSide::Unstaged, entry.worktree == "R"),
                IndexMutation::Unstage => (DiffSide::Staged, entry.index == "R"),
            };
            if !entry.has_changes(side) {
                continue;
            }
            let original = entry.original_path.as_deref().filter(|_| renamed);
            for affected in [Some(entry.path.as_str()), original].into_iter().flatten() {
                let overlaps = paths.iter().any(|path| {
                    Path::new(path).starts_with(affected) || Path::new(affected).starts_with(path)
                });
                ensure!(
                    !overlaps || paths.contains(affected),
                    "Select all changed paths in the file and directory replacement"
                );
            }
        }
        for entry in skipped {
            let status = match operation {
                IndexMutation::Stage => entry.worktree,
                IndexMutation::Unstage => entry.index,
            };
            if status == b' ' || (matches!(operation, IndexMutation::Unstage) && status == b'?') {
                continue;
            }
            let affects_unselected = paths.iter().any(|selected| {
                let selected = selected.as_bytes();
                related_git_paths(selected, &entry.path)
                    || (status == b'R'
                        && entry
                            .original
                            .as_ref()
                            .is_some_and(|original| related_git_paths(selected, original)))
            });
            ensure!(
                !affects_unselected,
                "Cannot change selected files without also changing a path that is not UTF-8"
            );
        }
        Ok(Self::Index { operation, paths })
    }

    fn discard(
        repository: &Repository,
        selected: Vec<&GitEntry>,
        execution: &impl Execution,
    ) -> Result<Self> {
        let mut restore = BTreeSet::new();
        let mut delete = Vec::new();
        for entry in selected {
            let path = repository.file_mutation_path(&entry.path)?;
            let indexed = repository.git_checked(
                &[
                    "--literal-pathspecs",
                    "ls-files",
                    "--stage",
                    "-z",
                    "--",
                    &entry.path,
                ],
                execution,
            )?;
            ensure!(
                !indexed.starts_with(b"160000 "),
                "Discard submodule changes in the submodule repository"
            );
            if entry.worktree == "R"
                && let Some(original) = &entry.original_path
            {
                validate_relative(original)?;
                restore.insert(original.clone());
            }
            if entry.untracked || indexed.is_empty() {
                if let Ok(metadata) = repository.file_system.symlink_metadata(&path) {
                    ensure!(!metadata.is_dir(), "Cannot delete an untracked directory");
                    delete.push(path);
                }
            } else {
                restore.insert(entry.path.clone());
            }
        }
        for path in &restore {
            repository.ensure_discard_preserves_worktree_paths(path)?;
        }
        Ok(Self::Discard { restore, delete })
    }

    fn prepare(
        repository: &Repository,
        request: FileMutationRequest,
        execution: &impl Execution,
    ) -> Result<Self> {
        ensure!(!request.entries.is_empty(), "No Git changes selected");
        let (current, skipped) =
            repository.worktree_changes(SubmoduleStatus::IgnoreDirty, execution)?;
        let mut selected = Vec::new();
        for requested in &request.entries {
            validate_relative(&requested.path)?;
            ensure!(!requested.path.is_empty(), "Git path must not be empty");
            let entry = current
                .iter()
                .find(|entry| {
                    entry.path == requested.path
                        && entry.original_path == requested.original_path
                        && entry.index == requested.index
                        && entry.worktree == requested.worktree
                        && entry.untracked == requested.untracked
                })
                .context("Git changes changed; refresh and select the files again")?;
            ensure!(
                entry.staging_status() != StagingStatus::Conflict,
                "Cannot change a selection containing unresolved conflicts"
            );
            selected.push(entry);
        }
        match request.operation {
            FileMutation::Stage => Self::index(IndexMutation::Stage, selected, &current, skipped),
            FileMutation::Unstage => {
                Self::index(IndexMutation::Unstage, selected, &current, skipped)
            }
            FileMutation::Discard => Self::discard(repository, selected, execution),
        }
    }

    fn execute(self, repository: &Repository, execution: &impl Execution) -> Result<()> {
        match self {
            Self::Index { operation, paths } => {
                let args: &[&str] = match operation {
                    IndexMutation::Stage => &["add", "-A"],
                    IndexMutation::Unstage => {
                        let head = repository.git(&["rev-parse", "--verify", "HEAD"], execution)?;
                        if head.status.success() {
                            &["reset", "--quiet", "HEAD"]
                        } else {
                            &[
                                "rm",
                                "--cached",
                                "--quiet",
                                "--ignore-unmatch",
                                "--force",
                                "-r",
                            ]
                        }
                    }
                };
                repository.mutate_paths(args, &paths, execution)
            }
            Self::Discard { restore, delete } => {
                if !restore.is_empty() {
                    repository.mutate_paths(&["restore", "--worktree"], &restore, execution)?;
                }
                for path in delete {
                    repository
                        .file_system
                        .remove_file(&path)
                        .with_context(|| format!("delete untracked file {}", path.display()))?;
                }
                Ok(())
            }
        }
    }
}

impl Repository {
    pub fn mutate_files(
        &self,
        request: FileMutationRequest,
        execution: &impl Execution,
    ) -> Result<()> {
        FileMutationPlan::prepare(self, request, execution)?.execute(self, execution)
    }
}
