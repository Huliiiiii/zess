use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use git2::{
    Delta, Diff, DiffDelta, DiffFindOptions, DiffFlags, DiffOptions, ErrorCode, Patch,
    Repository as GitRepository,
};
use gix::{bstr::BStr, quote::ansi_c};

use super::LineStats;
use crate::{DiffSide, Execution, GitWorktreeSnapshot, NativeGitQueries};
use zess_platform::FileSystem;

const UNTRACKED_SIZE_LIMIT: u64 = 1024 * 1024;

impl NativeGitQueries {
    fn renamed_worktree_files<'repo>(
        repository: &'repo GitRepository,
        prefix: &Path,
        candidates: &[&str],
        cancellation: &dyn Execution,
    ) -> Result<Diff<'repo>> {
        cancellation.check()?;
        let mut options = DiffOptions::new();
        options
            .show_untracked_content(true)
            .recurse_untracked_dirs(true)
            .ignore_submodules(true)
            .disable_pathspec_match(true);
        for path in candidates {
            options.pathspec(prefix.join(path));
        }
        let mut diff = repository.diff_index_to_workdir(None, Some(&mut options))?;
        cancellation.check()?;
        diff.find_similar(Some(
            DiffFindOptions::new().renames(true).for_untracked(true),
        ))?;
        cancellation.check()?;
        Ok(diff)
    }

    pub(super) fn git_worktree_renames(
        &self,
        root: &Path,
        candidates: &[&str],
        cancellation: &dyn Execution,
    ) -> Result<Vec<(String, String)>> {
        let repository = self
            .libgit2_repository(root)?
            .context("Git repository not found")?;
        let prefix = self.git_workspace_prefix(root, &repository)?;
        let diff = Self::renamed_worktree_files(&repository, &prefix, candidates, cancellation)?;
        Ok(diff
            .deltas()
            .filter_map(|delta| rename_paths(&delta, &prefix))
            .map(|(source, destination)| (source.to_owned(), destination.to_owned()))
            .collect())
    }

    pub(super) fn git_worktree_rename_patch(
        &self,
        root: &Path,
        original: &str,
        path: &str,
        cancellation: &dyn Execution,
    ) -> Result<String> {
        let repository = self
            .libgit2_repository(root)?
            .context("Git repository not found")?;
        let prefix = self.git_workspace_prefix(root, &repository)?;
        let diff =
            Self::renamed_worktree_files(&repository, &prefix, &[original, path], cancellation)?;
        let index = diff
            .deltas()
            .position(|delta| rename_paths(&delta, &prefix) == Some((original, path)))
            .context("Git rename changed; refresh the file list")?;
        let mut patch = Patch::from_diff(&diff, index)?.context("Git rename patch unavailable")?;
        let bytes = patch.to_buf()?;
        let raw = std::str::from_utf8(&bytes)?;
        if prefix.as_os_str().is_empty() {
            return Ok(raw.to_owned());
        }
        // libgit2 writes repository-relative headers. Git apply adds the
        // workspace prefix once, after validating both paths of the selection.
        Ok(workspace_rename_patch(raw, original, path))
    }

    pub(crate) fn git_worktree_counts(
        &self,
        snapshot: &GitWorktreeSnapshot,
        cancellation: &dyn Execution,
    ) -> Result<HashMap<String, Option<LineStats>>> {
        cancellation.check()?;
        let root = &snapshot.workspace;
        let repository = self
            .libgit2_repository(root)
            .with_context(|| format!("open Git repository at {}", root.display()))?
            .context("Git repository not found")?;
        let tree = match repository.head() {
            Ok(head) => Some(head.peel_to_tree().context("read HEAD tree")?),
            Err(error) if matches!(error.code(), ErrorCode::UnbornBranch | ErrorCode::NotFound) => {
                None
            }
            Err(error) => return Err(error).context("resolve HEAD"),
        };
        let prefix = self.git_workspace_prefix(root, &repository)?;
        let mut options = diff_options(&prefix);
        options
            .show_untracked_content(true)
            .recurse_untracked_dirs(true);
        // This compares HEAD directly with the final worktree, including staged
        // additions, rather than adding the two sides of the index together.
        let mut diff = repository
            .diff_tree_to_workdir_with_index(tree.as_ref(), Some(&mut options))
            .context("compare HEAD with index and working tree")?;
        cancellation.check()?;
        diff.find_similar(Some(DiffFindOptions::new().renames(true)))
            .context("detect renamed files")?;
        let mut counts = diff_counts(
            &diff,
            &prefix,
            root,
            self.file_system.as_ref(),
            cancellation,
        )?;

        // HEAD can contain staged deletions unrelated to the Index-to-worktree
        // pairs. Count only the moves already published by this status scan.
        let mut renames = HashMap::new();
        for entry in &snapshot.entries {
            if entry.status.is_rename(DiffSide::Unstaged)
                && let Some(source) = entry.original_path.as_deref()
            {
                renames.insert(entry.path.as_str(), source);
            }
        }
        if !renames.is_empty() {
            let candidates = renames
                .iter()
                .flat_map(|(&new, &old)| [old, new])
                .collect::<Vec<_>>();
            let diff =
                Self::renamed_worktree_files(&repository, &prefix, &candidates, cancellation)?;
            for (index, delta) in diff.deltas().enumerate() {
                cancellation.check()?;
                if let Some((source, path)) = rename_paths(&delta, &prefix)
                    && renames.get(path).copied() == Some(source)
                {
                    counts.insert(path.to_owned(), line_stats(&diff, &delta, index, path)?);
                }
            }
        }
        Ok(counts)
    }

    pub(super) fn git_commit_counts(
        &self,
        root: &Path,
        oid: &str,
        cancellation: &dyn Execution,
    ) -> Result<HashMap<String, Option<LineStats>>> {
        cancellation.check()?;
        let repository = self
            .libgit2_repository(root)
            .with_context(|| format!("open Git repository at {}", root.display()))?
            .context("Git repository not found")?;
        let commit = repository
            .revparse_single(oid)?
            .peel_to_commit()
            .context("read commit for line counts")?;
        let tree = commit.tree()?;
        let parent = if commit.parent_count() == 0 {
            None
        } else {
            Some(commit.parent(0)?.tree()?)
        };
        let prefix = self.git_workspace_prefix(root, &repository)?;
        let mut options = diff_options(&prefix);
        let mut diff = repository
            .diff_tree_to_tree(parent.as_ref(), Some(&tree), Some(&mut options))
            .context("compare commit with its first parent")?;
        cancellation.check()?;
        diff.find_similar(Some(DiffFindOptions::new().renames(true)))
            .context("detect renamed files")?;
        // Commit name-status paths are repository-relative.
        diff_counts(
            &diff,
            Path::new(""),
            root,
            self.file_system.as_ref(),
            cancellation,
        )
    }

    pub(super) fn git_workspace_prefix(
        &self,
        workspace: &Path,
        repository: &GitRepository,
    ) -> Result<std::path::PathBuf> {
        let root = self.file_system.canonicalize(
            repository
                .workdir()
                .context("Git repository has no working directory")?,
        )?;
        Ok(workspace.strip_prefix(root)?.to_owned())
    }
}

fn rename_paths<'a>(delta: &DiffDelta<'a>, prefix: &Path) -> Option<(&'a str, &'a str)> {
    if delta.status() != Delta::Renamed {
        return None;
    }
    Some((
        workspace_delta_path(delta.old_file().path_bytes()?, prefix)?,
        workspace_delta_path(delta.new_file().path_bytes()?, prefix)?,
    ))
}

// DiffFile::path assumes the bytes are UTF-8 on Windows.
fn workspace_delta_path<'a>(bytes: &'a [u8], prefix: &Path) -> Option<&'a str> {
    Path::new(std::str::from_utf8(bytes).ok()?)
        .strip_prefix(prefix)
        .ok()?
        .to_str()
}

fn workspace_rename_patch(raw: &str, source: &str, destination: &str) -> String {
    use std::fmt::Write;

    let quote = |path: &str| ansi_c::quote(BStr::new(path)).to_string();
    let old = quote(&format!("a/{source}"));
    let new = quote(&format!("b/{destination}"));
    let mut patch = String::with_capacity(raw.len());
    let header_end = raw.find("\n@@ ").map_or(raw.len(), |at| at + 1);
    for line in raw[..header_end].split_inclusive('\n') {
        if line.starts_with("diff --git ") {
            writeln!(patch, "diff --git {old} {new}").unwrap();
        } else if line.starts_with("rename from ") {
            writeln!(patch, "rename from {}", quote(source)).unwrap();
        } else if line.starts_with("rename to ") {
            writeln!(patch, "rename to {}", quote(destination)).unwrap();
        } else if line.starts_with("--- ") {
            writeln!(patch, "--- {old}").unwrap();
        } else if line.starts_with("+++ ") {
            writeln!(patch, "+++ {new}").unwrap();
        } else if line.starts_with("Binary files ") {
            writeln!(patch, "Binary files {old} and {new} differ").unwrap();
        } else {
            patch.push_str(line);
        }
    }
    patch.push_str(&raw[header_end..]);
    patch
}

fn diff_options(prefix: &Path) -> DiffOptions {
    let mut options = DiffOptions::new();
    options.include_typechange(true).context_lines(0);
    if !prefix.as_os_str().is_empty() {
        options.disable_pathspec_match(true).pathspec(prefix);
    }
    options
}

fn diff_counts(
    diff: &Diff<'_>,
    prefix: &Path,
    workspace: &Path,
    file_system: &dyn FileSystem,
    cancellation: &dyn Execution,
) -> Result<HashMap<String, Option<LineStats>>> {
    let mut counts = HashMap::new();
    // git2 exposes no cancellation callback for diff generation, rename
    // detection or an individual patch calculation. Keep those calls on the
    // service worker and observe cancellation between files and C calls.
    for (index, delta) in diff.deltas().enumerate() {
        cancellation.check()?;
        let file = delta.new_file();
        let path = file.path_bytes().context("Git delta has no path")?;
        let Some(path) = workspace_delta_path(path, prefix) else {
            continue;
        };
        if delta.status() == Delta::Conflicted {
            counts.insert(path.into(), None);
            continue;
        }
        if delta.status() == Delta::Untracked {
            let metadata = match file_system.symlink_metadata(&workspace.join(path)) {
                Ok(metadata) => Some(metadata),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            };
            if metadata.is_none_or(|metadata| {
                metadata.len() > UNTRACKED_SIZE_LIMIT
                    || !(metadata.is_file() || metadata.is_symlink())
            }) {
                counts.insert(path.into(), None);
                continue;
            }
        }
        let stats = line_stats(diff, &delta, index, path)?;
        cancellation.check()?;
        counts.insert(path.into(), stats);
    }
    cancellation.check()?;
    Ok(counts)
}

fn line_stats(
    diff: &Diff<'_>,
    delta: &DiffDelta<'_>,
    index: usize,
    path: &str,
) -> Result<Option<LineStats>> {
    let patch =
        Patch::from_diff(diff, index).with_context(|| format!("read line changes in {path}"))?;
    if delta.flags().contains(DiffFlags::BINARY) {
        return Ok(None);
    }
    let (_, additions, deletions) = patch
        .map(|patch| patch.line_stats())
        .transpose()
        .with_context(|| format!("count changed lines in {path}"))?
        .unwrap_or((0, 0, 0));
    Ok(Some(LineStats {
        additions: additions as u64,
        deletions: deletions as u64,
    }))
}
