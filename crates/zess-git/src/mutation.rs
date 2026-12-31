use std::{
    collections::{BTreeMap, BTreeSet},
    io::ErrorKind,
    path::{Path, PathBuf},
};

use zess_platform::{NativePlatform, ProcessSpec};

use anyhow::{Context, Result, bail, ensure};

use crate::{
    DiffSide, Execution, GitEntry, Repository, SkippedGitEntry, StagingStatus, SubmoduleStatus,
    WorktreeEntryStatus, validate_relative,
};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, PartialEq)]
pub enum FileMutation {
    Stage,
    Unstage,
    Discard,
}

impl FileMutation {
    pub const fn side(self) -> DiffSide {
        match self {
            Self::Stage | Self::Discard => DiffSide::Unstaged,
            Self::Unstage => DiffSide::Staged,
        }
    }

    pub fn affected_original_path(self, entry: &GitEntry) -> Option<&str> {
        entry
            .original_path
            .as_deref()
            .filter(|_| entry.status.is_rename(self.side()))
    }
}

pub struct FileMutationRequest {
    pub operation: FileMutation,
    pub entries: Vec<GitEntry>,
}

const COMMIT: &str = "commit";
const AMEND: &str = "--amend";
const NO_EDIT: &str = "--no-edit";
const FETCH: &str = "fetch";
const ALL: &str = "--all";
const PULL: &str = "pull";
const FF_ONLY: &str = "--ff-only";
const PUSH: &str = "push";
const SET_UPSTREAM: &str = "--set-upstream";
const UPSTREAM_SHORT: &str = "-u";

pub enum GitCommand<E = ()> {
    Commit(CommitCommand<E>),
    Remote(RemoteCommand),
}

pub enum CommitCommand<E> {
    Edit { amend: bool, editor: E },
    AmendNoEdit,
}

pub struct RemoteCommand {
    operation: &'static str,
    option: Option<&'static str>,
    target: Vec<String>,
}

impl RemoteCommand {
    pub fn is_push(&self) -> bool {
        self.operation == PUSH
    }
}

enum CommandKind {
    Commit,
    Amend,
    AmendNoEdit,
    Fetch,
    FetchAll,
    Pull,
    Push,
    PushUpstream,
}

const COMMANDS: &[(&[&str], CommandKind)] = &[
    (&[COMMIT], CommandKind::Commit),
    (&[COMMIT, AMEND], CommandKind::Amend),
    (&[COMMIT, AMEND, NO_EDIT], CommandKind::AmendNoEdit),
    (&[COMMIT, NO_EDIT, AMEND], CommandKind::AmendNoEdit),
    (&[FETCH], CommandKind::Fetch),
    (&[FETCH, ALL], CommandKind::FetchAll),
    (&[PULL], CommandKind::Pull),
    (&[PULL, FF_ONLY], CommandKind::Pull),
    (&[PUSH], CommandKind::Push),
    (&[PUSH, UPSTREAM_SHORT], CommandKind::PushUpstream),
    (&[PUSH, SET_UPSTREAM], CommandKind::PushUpstream),
];

impl GitCommand {
    pub fn completions() -> BTreeMap<&'static [&'static str], Vec<String>> {
        let mut completions: BTreeMap<_, Vec<String>> = BTreeMap::new();
        for &(words, _) in COMMANDS {
            for (index, &word) in words.iter().enumerate() {
                let values = completions.entry(&words[..index]).or_default();
                if !values.iter().any(|value| value == word) {
                    values.push(word.to_owned());
                }
            }
        }
        completions
    }
}

impl std::str::FromStr for GitCommand {
    type Err = anyhow::Error;

    fn from_str(input: &str) -> Result<Self> {
        let words = input.split_whitespace().collect::<Vec<_>>();
        let target_start = words
            .iter()
            .enumerate()
            .position(|(index, word)| index > 0 && !word.starts_with('-'))
            .unwrap_or(words.len());
        let (options, target) = words.split_at(target_start);
        let Some((_, kind)) = COMMANDS.iter().find(|(words, _)| *words == options) else {
            bail!(
                "expected git commit [--amend [--no-edit]], fetch [--all|remote], pull [--ff-only] [remote branch], or push [-u|--set-upstream] [remote branch]"
            );
        };
        let (operation, option) = match kind {
            CommandKind::Commit | CommandKind::Amend => {
                ensure!(target.is_empty(), "git commit does not accept paths");
                return Ok(Self::Commit(CommitCommand::Edit {
                    amend: matches!(kind, CommandKind::Amend),
                    editor: (),
                }));
            }
            CommandKind::AmendNoEdit => {
                ensure!(target.is_empty(), "git commit does not accept paths");
                return Ok(Self::Commit(CommitCommand::AmendNoEdit));
            }
            CommandKind::Fetch => {
                ensure!(target.len() <= 1, "git fetch accepts at most one remote");
                (FETCH, None)
            }
            CommandKind::FetchAll => {
                ensure!(
                    target.is_empty(),
                    "git fetch --all does not accept a remote"
                );
                (FETCH, Some(ALL))
            }
            CommandKind::Pull => (PULL, Some(FF_ONLY)),
            CommandKind::Push => (PUSH, None),
            CommandKind::PushUpstream => (PUSH, Some(SET_UPSTREAM)),
        };
        ensure!(
            matches!(target, [] | [_, _]) || operation == FETCH,
            "git {operation} expects a remote and branch together"
        );
        ensure!(
            !target.iter().any(|word| word.starts_with('-')),
            "unsupported git {operation} option"
        );
        if let [_, branch] = target {
            ensure!(
                !branch.starts_with('+') && !branch.contains([':', '*']),
                "git {operation} expects a branch name"
            );
        }
        Ok(Self::Remote(RemoteCommand {
            operation,
            option,
            target: target.iter().map(|word| (*word).to_owned()).collect(),
        }))
    }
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
    pub fn run_remote_command(
        &self,
        command: &RemoteCommand,
        execution: &impl Execution,
    ) -> Result<String> {
        if let Some(remote) = command.target.first() {
            self.git_checked(&["remote", "get-url", remote], execution)?;
        }
        let mut args = vec![command.operation];
        args.extend(command.option);
        args.extend(command.target.iter().map(String::as_str));
        self.git_checked(&args, execution)?;
        Ok(format!("git {} completed", command.operation))
    }

    pub fn commit(
        &self,
        commit: &CommitCommand<PathBuf>,
        publish_message_path: impl FnOnce(PathBuf),
        execution: &impl Execution,
    ) -> Result<String> {
        let (args, endpoint): (&[&str], _) = match commit {
            CommitCommand::Edit { amend, editor } => {
                let args: &[&str] = if *amend { &[COMMIT, AMEND] } else { &[COMMIT] };
                (args, Some(editor))
            }
            CommitCommand::AmendNoEdit => (&[COMMIT, AMEND, NO_EDIT], None),
        };
        let mut command = self.file_mutation_command(args);
        if let Some(endpoint) = endpoint {
            let editor = NativePlatform
                .helper_executable()
                .context("locate Git editor executable")?;
            let path = self.git_checked(
                &[
                    "rev-parse",
                    "--path-format=absolute",
                    "--git-path",
                    "COMMIT_EDITMSG",
                ],
                execution,
            )?;
            let path = PathBuf::from(
                std::str::from_utf8(&path)?
                    .strip_suffix('\n')
                    .context("invalid Git commit message path")?,
            );
            command
                .env("GIT_EDITOR", r#""$ZESS_GIT_EDITOR" --git-editor"#)
                .env("ZESS_GIT_EDITOR", editor)
                .env("ZESS_GIT_EDITOR_ENDPOINT", endpoint)
                .env("ZESS_GIT_MESSAGE_PATH", &path);
            publish_message_path(path);
        }

        let output = execution.output(&command).context("run git commit")?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let diagnostic = [stderr.trim_end(), stdout.trim_end()].join("\n");
            bail!("git commit: {}", diagnostic.trim());
        }
        Ok(stdout
            .lines()
            .next()
            .unwrap_or("git commit completed")
            .to_owned())
    }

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

enum FileMutationPlan {
    Index {
        side: DiffSide,
        paths: BTreeSet<String>,
    },
    Discard {
        restore: BTreeSet<String>,
        delete: Vec<PathBuf>,
    },
}

impl FileMutationPlan {
    fn index(
        operation: FileMutation,
        selected: Vec<&GitEntry>,
        current: &[GitEntry],
        skipped: Vec<SkippedGitEntry>,
    ) -> Result<Self> {
        let side = operation.side();
        let mut paths = BTreeSet::new();
        for entry in selected {
            paths.insert(entry.path.clone());
            if let Some(original) = operation.affected_original_path(entry) {
                validate_relative(original)?;
                paths.insert(original.to_owned());
            }
        }
        for entry in current {
            if !entry.has_changes(side) {
                continue;
            }
            let original = operation.affected_original_path(entry);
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
            if !entry.status.has_changes(side) {
                continue;
            }
            let affects_unselected = paths.iter().any(|selected| {
                let selected = selected.as_bytes();
                related_git_paths(selected, &entry.path)
                    || (entry.status.is_rename(side)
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
        Ok(Self::Index { side, paths })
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
            if let Some(original) = FileMutation::Discard.affected_original_path(entry) {
                validate_relative(original)?;
                restore.insert(original.to_owned());
            }
            if entry.status == WorktreeEntryStatus::Untracked || indexed.is_empty() {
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
        request: &FileMutationRequest,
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
                .find(|entry| entry.same_worktree_change(requested))
                .context("Git changes changed; refresh and select the files again")?;
            ensure!(
                entry.staging_status() != StagingStatus::Conflict,
                "Cannot change a selection containing unresolved conflicts"
            );
            selected.push(entry);
        }
        match request.operation {
            FileMutation::Stage | FileMutation::Unstage => {
                Self::index(request.operation, selected, &current, skipped)
            }
            FileMutation::Discard => Self::discard(repository, selected, execution),
        }
    }

    fn execute(self, repository: &Repository, execution: &impl Execution) -> Result<()> {
        match self {
            Self::Index { side, paths } => {
                let args: &[&str] = match side {
                    DiffSide::Unstaged => &["add", "-A"],
                    DiffSide::Staged => {
                        if repository.head_oid(execution)?.is_some() {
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
        request: &FileMutationRequest,
        execution: &impl Execution,
    ) -> Result<()> {
        FileMutationPlan::prepare(self, request, execution)?.execute(self, execution)
    }
}
