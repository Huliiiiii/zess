use std::{
    collections::{HashMap, HashSet},
    ffi::{OsStr, OsString},
    path::{Component, Path, PathBuf},
    process::Output,
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use zess_platform::{FileSystem, NativeFileSystem, ProcessSpec};

/// A slash-separated path reported by Git, relative to the workspace.
#[derive(Clone, Copy)]
pub struct GitPath<'a>(&'a str);

impl<'a> GitPath<'a> {
    pub const fn new(path: &'a str) -> Self {
        Self(path)
    }

    pub const fn as_str(self) -> &'a str {
        self.0
    }

    pub fn parent_and_name(self) -> (Option<Self>, &'a str) {
        match self.0.rsplit_once('/') {
            Some((parent, name)) => (Some(Self(parent)), name),
            None => (None, self.0),
        }
    }

    pub fn components(self) -> impl Iterator<Item = &'a str> {
        self.0.split('/')
    }

    pub fn depth(self) -> usize {
        self.0.matches('/').count()
    }
}

impl std::fmt::Display for GitPath<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

pub struct SelectedPath {
    pub path: String,
    pub directory: bool,
}

fn git_query_output(output: Output, query: &str) -> Result<Option<Vec<u8>>> {
    match output.status.code() {
        Some(0) => Ok(Some(output.stdout)),
        Some(1) => Ok(None),
        _ => bail!(
            "{query}: {} ({})",
            String::from_utf8_lossy(&output.stderr).trim(),
            output.status
        ),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ComparisonContent<T> {
    Text(T),
    Binary,
}

impl ComparisonContent<String> {
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        match String::from_utf8(bytes) {
            Ok(text) if !text.contains('\0') => Self::Text(text),
            _ => Self::Binary,
        }
    }

    pub fn read_text(file: impl std::io::Read) -> std::io::Result<Self> {
        use std::io::{BufRead, BufReader, Read};

        let mut file = BufReader::new(file);
        let prefix = file.fill_buf()?;
        let binary_prefix = prefix.contains(&0)
            || std::str::from_utf8(prefix).is_err_and(|error| error.error_len().is_some());
        if binary_prefix {
            return Ok(Self::Binary);
        }

        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(Self::from_bytes(bytes))
    }
}

pub mod ignore;
mod live_diff;
mod staged_diff;
pub use staged_diff::{IndexBlob, StagedDiff};
pub mod mutation;
pub mod patch;
mod renderer;
pub use live_diff::{
    FilteredIndexEntry, GitIndexVersion, INDEX_STAGING_PREFIX, IndexIdentity, IndexSnapshot,
    LineChange, ProjectEdit, StagedLines, UnsupportedIndexEntry, compare_lines, select_lines,
};
pub use renderer::{DiffRenderOptions, DiffRenderer, PagerCommand};
mod queries;
mod stats;
mod status;
pub use queries::{GitQueries, NativeGitQueries, RepositoryLocation};
pub use status::{CommitFileStatus, MergeConflict, TrackedChange, WorktreeEntryStatus};
#[cfg(test)]
mod tests;

pub trait Execution {
    /// Returns inherited values from this execution context. Implementations that
    /// inherit an external environment must expose it here; the default exposes none.
    fn environment(&self, _name: &OsStr) -> Option<OsString> {
        None
    }
    fn check(&self) -> Result<()>;
    fn output(&self, command: &ProcessSpec) -> Result<Output>;
    fn output_with_input(&self, command: &ProcessSpec, input: &[u8]) -> Result<Output>;
    fn output_mutation(&self, command: &ProcessSpec, input: &[u8]) -> Result<Output> {
        self.output_with_input(command, input)
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffSide {
    Staged,
    Unstaged,
}

impl DiffSide {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Staged => "staged",
            Self::Unstaged => "unstaged",
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct DiffTarget {
    pub path: String,
    pub original_path: Option<String>,
}

impl DiffTarget {
    pub fn borrowed<'a>(path: &'a str, original_path: Option<&'a str>) -> impl Serialize + 'a {
        #[derive(Serialize)]
        struct DiffTargetRef<'a> {
            path: &'a str,
            original_path: Option<&'a str>,
        }
        DiffTargetRef {
            path,
            original_path,
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DiffSource {
    Changes { side: DiffSide },
    Commit { commit: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FileDiff {
    pub target: DiffTarget,
    pub raw: String,
    #[serde(default)]
    pub rendered: Option<RenderedDiff>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RenderedDiff {
    #[serde(default)]
    pub file_header: bool,
    pub text: String,
    pub repository_root: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GitDiff {
    pub source: DiffSource,
    pub files: Vec<FileDiff>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_parent: Option<String>,
}

pub struct Blob {
    pub repository: String,
    pub commit: String,
    pub path: String,
    pub oid: String,
    pub bytes: Arc<Vec<u8>>,
}

pub enum BlobRead {
    File(Blob),
    Missing,
    UnsupportedObject,
    TooLarge,
}

pub struct DiffColors {
    pub added: Option<Vec<u8>>,
    pub deleted: Option<Vec<u8>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineStats {
    pub additions: u64,
    pub deletions: u64,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileStatus {
    Added,
    Modified,
    Deleted,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StagingStatus {
    Staged,
    Unstaged,
    Both,
    Untracked,
    Conflict,
    Unmodified,
    Ignored,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GitDecoration {
    pub path: String,
    pub original_path: Option<String>,
    pub status: FileStatus,
    pub staging_status: StagingStatus,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitEntry {
    pub path: String,
    pub original_path: Option<String>,
    #[serde(
        flatten,
        serialize_with = "WorktreeEntryStatus::serialize_porcelain",
        deserialize_with = "WorktreeEntryStatus::deserialize_porcelain"
    )]
    pub status: WorktreeEntryStatus,
    pub line_stats: Option<LineStats>,
}

impl GitEntry {
    pub fn same_worktree_change(&self, other: &Self) -> bool {
        self.path == other.path
            && self.original_path == other.original_path
            && self.status == other.status
    }

    pub fn has_changes(&self, side: DiffSide) -> bool {
        self.status.has_changes(side)
    }

    pub const fn staging_status(&self) -> StagingStatus {
        self.status.staging_status()
    }

    pub const fn file_status(&self) -> FileStatus {
        self.status.file_status()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct GitStatusRevision(u64);

impl GitStatusRevision {
    /// Identifies a physical status scan and the publications it produces.
    pub fn next() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};

        static NEXT_SCAN: AtomicU64 = AtomicU64::new(0);
        Self(NEXT_SCAN.fetch_add(1, Ordering::Relaxed))
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitLineCountPhase {
    Pending,
    Complete,
    Failed,
}

#[derive(PartialEq, Eq)]
pub struct GitWorktreeScope<'a> {
    worktree: &'a Path,
    workspace: &'a Path,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitWorktreeSnapshot {
    pub worktree: PathBuf,
    pub workspace: PathBuf,
    pub scan: GitStatusRevision,
    pub line_counts: GitLineCountPhase,
    pub entries: Vec<GitEntry>,
    pub path_warning: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitWorktreeDelta {
    pub worktree: PathBuf,
    pub workspace: PathBuf,
    pub base: GitStatusRevision,
    pub base_line_counts: GitLineCountPhase,
    pub scan: GitStatusRevision,
    pub line_counts: GitLineCountPhase,
    pub upserted: Vec<GitEntry>,
    pub removed: Vec<String>,
    pub changed_comparisons: Vec<String>,
    pub path_warning: Option<String>,
}

impl GitWorktreeDelta {
    pub fn scope(&self) -> GitWorktreeScope<'_> {
        GitWorktreeScope {
            worktree: &self.worktree,
            workspace: &self.workspace,
        }
    }
}

impl GitWorktreeSnapshot {
    pub fn scope(&self) -> GitWorktreeScope<'_> {
        GitWorktreeScope {
            worktree: &self.worktree,
            workspace: &self.workspace,
        }
    }

    /// Whether both publications contain the same scan and changes at every entry index.
    pub fn same_ordered_items(&self, other: &Self) -> bool {
        self.scope() == other.scope()
            && self.scan == other.scan
            && self.entries.len() == other.entries.len()
            && self
                .entries
                .iter()
                .zip(&other.entries)
                .all(|(entry, other)| entry.same_worktree_change(other))
    }

    pub fn delta_from(&self, base: &Self) -> Option<GitWorktreeDelta> {
        if self.scope() != base.scope() || self.scan < base.scan {
            return None;
        }
        // A staged deletion and a recreated untracked file can share a path.
        // A path-keyed delta cannot represent either end of that transition.
        let mut previous = std::collections::BTreeMap::new();
        for entry in &base.entries {
            if previous.insert(entry.path.as_str(), Some(entry)).is_some() {
                return None;
            }
        }
        let mut upserted = Vec::new();
        for entry in &self.entries {
            match previous.insert(entry.path.as_str(), None) {
                Some(None) => return None,
                Some(Some(old)) if old == entry => {}
                _ => upserted.push(entry.clone()),
            }
        }
        let removed = previous
            .into_iter()
            .filter_map(|(path, old)| old.map(|_| path.to_owned()))
            .collect();
        Some(GitWorktreeDelta {
            worktree: self.worktree.clone(),
            workspace: self.workspace.clone(),
            base: base.scan,
            base_line_counts: base.line_counts,
            scan: self.scan,
            line_counts: self.line_counts,
            upserted,
            removed,
            changed_comparisons: Vec::new(),
            path_warning: self.path_warning.clone(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "status", rename_all = "snake_case")]
pub enum GitWorktreeUpdate {
    Snapshot(GitWorktreeSnapshot),
    Delta(GitWorktreeDelta),
}

impl GitWorktreeUpdate {
    pub const fn position(&self) -> (GitStatusRevision, GitLineCountPhase) {
        match self {
            Self::Snapshot(status) => (status.scan, status.line_counts),
            Self::Delta(status) => (status.scan, status.line_counts),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitStageUpdate {
    pub worktree: PathBuf,
    pub workspace: PathBuf,
    pub scan: GitStatusRevision,
    pub delta: Option<GitWorktreeDelta>,
}

impl GitStageUpdate {
    pub fn scope(&self) -> GitWorktreeScope<'_> {
        GitWorktreeScope {
            worktree: &self.worktree,
            workspace: &self.workspace,
        }
    }
}

pub struct WorktreeStatus {
    pub snapshot: GitWorktreeSnapshot,
    pub line_count_error: Option<anyhow::Error>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Commit {
    pub oid: String,
    pub author: String,
    pub date: String,
    pub message: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CommitFile {
    pub path: String,
    pub status: CommitFileStatus,
    pub original_path: Option<String>,
    pub additions: Option<u64>,
    pub deletions: Option<u64>,
}

impl CommitFile {
    pub fn line_stats(&self) -> Option<LineStats> {
        Some(LineStats {
            additions: self.additions?,
            deletions: self.deletions?,
        })
    }
}

#[derive(Debug, Serialize)]
pub struct CommitFileList {
    pub files: Vec<CommitFile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path_warning: Option<String>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "zess_error::serialize_optional_error_message"
    )]
    pub line_count_error: Option<anyhow::Error>,
}

struct SkippedGitEntry {
    path: Vec<u8>,
    original: Option<Vec<u8>>,
    status: WorktreeEntryStatus,
}

fn path_warning(skipped: usize) -> Option<String> {
    match skipped {
        0 => None,
        1 => Some("Skipped 1 Git entry with a non-UTF-8 path".into()),
        _ => Some(format!(
            "Skipped {skipped} Git entries with non-UTF-8 paths"
        )),
    }
}

pub struct PatchRequest {
    pub path: String,
    pub original_path: Option<String>,
    pub side: DiffSide,
    pub raw: String,
    pub rows: Vec<std::ops::RangeInclusive<patch::PatchRow>>,
}

pub struct Repository {
    root: PathBuf,
    file_system: Arc<dyn FileSystem>,
    queries: Arc<dyn GitQueries>,
}

#[derive(Clone, Copy)]
enum SubmoduleStatus {
    IgnoreAll,
    IgnoreDirty,
}

enum UntrackedFiles {
    All,
    None,
}

#[derive(Default)]
struct GitFilterDriver {
    clean: bool,
    process: Option<bool>,
}

impl GitFilterDriver {
    fn cleans_content(&self) -> bool {
        // Git gives process precedence even when it is set to an empty command.
        self.process.unwrap_or(self.clean)
    }
}

impl Repository {
    pub fn diff_files(
        &self,
        source: &DiffSource,
        files: &[DiffTarget],
        options: &DiffRenderOptions,
        cancellation: &impl Execution,
    ) -> Result<GitDiff> {
        self.diff_files_with_renderer(source, files, Some(options), cancellation)
    }

    pub fn diff_files_raw(
        &self,
        source: &DiffSource,
        files: &[DiffTarget],
        cancellation: &impl Execution,
    ) -> Result<GitDiff> {
        self.diff_files_with_renderer(source, files, None, cancellation)
    }

    #[expect(
        clippy::similar_names,
        reason = "renderer is the configured process and rendered is the optional output of each file"
    )]
    fn diff_files_with_renderer(
        &self,
        source: &DiffSource,
        files: &[DiffTarget],
        options: Option<&DiffRenderOptions>,
        cancellation: &impl Execution,
    ) -> Result<GitDiff> {
        let renderer = options
            .map(|options| self.diff_renderer(options, cancellation))
            .transpose()?;
        let commit = match source {
            DiffSource::Changes { .. } => None,
            DiffSource::Commit { .. } if files.is_empty() => None,
            DiffSource::Commit { commit } => {
                let oid = commit_oid(commit)?;
                for target in files {
                    validate_relative(&target.path)?;
                    if let Some(original) = &target.original_path {
                        validate_relative(original)?;
                    }
                }
                Some((oid, self.commit_parent(oid, cancellation)?))
            }
        };
        let mut diffs = Vec::with_capacity(files.len());
        for target in files {
            cancellation.check()?;
            let raw = match source {
                DiffSource::Changes { side } => self.diff(
                    &target.path,
                    target.original_path.as_deref(),
                    Some(*side),
                    cancellation,
                )?,
                DiffSource::Commit { .. } => {
                    let (oid, parent) = commit
                        .as_ref()
                        .expect("a commit source should have its validated first parent");
                    self.commit_diff_from_parent(
                        oid,
                        parent.as_deref(),
                        &target.path,
                        target.original_path.as_deref(),
                        cancellation,
                    )?
                }
            };
            let rendered = if let Some(renderer) = &renderer {
                renderer.render(self, source, target, &raw, cancellation)?
            } else {
                None
            };
            diffs.push(FileDiff {
                target: target.clone(),
                raw,
                rendered,
            });
        }
        cancellation.check()?;
        // Script queries supply a renderer and must keep the public result shape unchanged.
        let commit_parent = if renderer.is_none() {
            commit.and_then(|(_, parent)| parent)
        } else {
            None
        };
        Ok(GitDiff {
            source: source.clone(),
            files: diffs,
            commit_parent,
        })
    }

    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        Self::with_file_system(root, Arc::new(NativeFileSystem))
    }

    pub fn with_file_system(
        root: impl AsRef<Path>,
        file_system: Arc<dyn FileSystem>,
    ) -> Result<Self> {
        let queries = Arc::new(NativeGitQueries::new(file_system.clone()));
        Self::with_backends(root, file_system, queries)
    }

    pub fn with_backends(
        root: impl AsRef<Path>,
        file_system: Arc<dyn FileSystem>,
        queries: Arc<dyn GitQueries>,
    ) -> Result<Self> {
        let root = file_system
            .canonicalize(root.as_ref())
            .context("cannot open Git workspace")?;
        anyhow::ensure!(
            file_system.metadata(&root)?.is_dir(),
            "Git workspace must be a directory"
        );
        Ok(Self {
            root,
            file_system,
            queries,
        })
    }

    pub fn head_oid(&self, execution: &impl Execution) -> Result<Option<String>> {
        let output = self.git(&["rev-parse", "--quiet", "--verify", "HEAD"], execution)?;
        git_query_output(output, "git rev-parse HEAD")?
            .map(|bytes| Ok(commit_oid(std::str::from_utf8(&bytes)?.trim_end())?.to_owned()))
            .transpose()
    }

    fn is_ignored(&self, directory: &Path, path: &str, execution: &impl Execution) -> Result<bool> {
        // check-ignore takes a pathname. A ./ prefix protects names beginning with ':'.
        let pathname = format!("./{path}");
        let mut command = self.git_command();
        command.current_dir(directory).args([
            "check-ignore",
            "--quiet",
            "--no-index",
            "--",
            &pathname,
        ]);
        let query = format!("git check-ignore {path:?}");
        let output = execution.output(&command).with_context(|| query.clone())?;
        Ok(git_query_output(output, &query)?.is_some())
    }

    pub fn log(&self, cancellation: &impl Execution) -> Result<Vec<Commit>> {
        if self.head_oid(cancellation)?.is_none() {
            return Ok(Vec::new());
        }
        let output = self.git_checked(
            &["log", "--format=%H%x00%an%x00%aI%x00%B", "-z"],
            cancellation,
        )?;
        let mut fields = output.split(|byte| *byte == 0);
        let mut commits = Vec::new();
        while let Some(oid) = fields.next().filter(|field| !field.is_empty()) {
            let mut next = || -> Result<String> {
                Ok(
                    std::str::from_utf8(fields.next().context("incomplete commit record")?)?
                        .to_owned(),
                )
            };
            commits.push(Commit {
                oid: std::str::from_utf8(oid)?.to_owned(),
                author: next()?,
                date: next()?,
                message: next()?,
            });
        }
        Ok(commits)
    }

    pub fn commit_file_list(
        &self,
        commit: &str,
        cancellation: &impl Execution,
    ) -> Result<CommitFileList> {
        let oid = commit_oid(commit)?;
        let parent = self.commit_parent(oid, cancellation)?;
        let output = self.commit_diff_output(
            oid,
            parent.as_deref(),
            "--name-status",
            &["."],
            cancellation,
        )?;
        let mut fields = output
            .split(|byte| *byte == 0)
            .filter(|field| !field.is_empty());
        let prefix = self.git_checked(&["rev-parse", "--show-prefix"], cancellation)?;
        let prefix = std::str::from_utf8(&prefix)?.trim_end_matches('\n');
        let mut files = Vec::new();
        let mut skipped = 0;
        while let Some(status) = fields.next() {
            cancellation.check()?;
            let status = CommitFileStatus::from_name_status(status)?;
            let first = fields.next().context("missing commit path")?;
            let (path, original) = if status.has_original_path() {
                (
                    fields
                        .next()
                        .context("missing rename or copy destination")?,
                    Some(first),
                )
            } else {
                (first, None)
            };
            let Some(path) = path.strip_prefix(prefix.as_bytes()) else {
                continue;
            };
            let original = original.and_then(|path| path.strip_prefix(prefix.as_bytes()));
            let (Ok(path), Ok(original)) = (
                std::str::from_utf8(path),
                original.map(std::str::from_utf8).transpose(),
            ) else {
                skipped += 1;
                continue;
            };
            files.push(CommitFile {
                path: path.into(),
                status,
                original_path: original.map(str::to_owned),
                additions: None,
                deletions: None,
            });
        }
        let stats = self
            .queries
            .commit_counts(&self.root, oid, cancellation)
            .and_then(|mut counts| {
                files
                    .iter()
                    .map(|file| {
                        counts
                            .remove(&format!("{prefix}{}", file.path))
                            .with_context(|| {
                                format!("missing commit line counts for {}", file.path)
                            })
                    })
                    .collect::<Result<Vec<_>>>()
            });
        cancellation.check()?;
        let line_count_error = match stats {
            Ok(stats) => {
                for (file, stats) in files.iter_mut().zip(stats) {
                    file.additions = stats.map(|stats| stats.additions);
                    file.deletions = stats.map(|stats| stats.deletions);
                }
                None
            }
            Err(error) => Some(error.context(format!("count changed lines in commit {commit}"))),
        };
        Ok(CommitFileList {
            files,
            path_warning: path_warning(skipped),
            line_count_error,
        })
    }

    pub fn commit_files(
        &self,
        commit: &str,
        cancellation: &impl Execution,
    ) -> Result<Vec<CommitFile>> {
        let CommitFileList {
            files,
            line_count_error,
            ..
        } = self.commit_file_list(commit, cancellation)?;
        line_count_error.map_or_else(|| Ok(files), Err)
    }

    pub fn commit_diff(
        &self,
        commit: &str,
        path: &str,
        original_path: Option<&str>,
        cancellation: &impl Execution,
    ) -> Result<String> {
        let oid = commit_oid(commit)?;
        validate_relative(path)?;
        let mut paths = vec![path];
        if let Some(original) = original_path {
            validate_relative(original)?;
            paths.push(original);
        }
        let parent = self.commit_parent(oid, cancellation)?;
        let output =
            self.commit_diff_output(oid, parent.as_deref(), "--patch", &paths, cancellation)?;
        Ok(String::from_utf8_lossy(&output).into_owned())
    }

    fn commit_diff_from_parent(
        &self,
        oid: &str,
        parent: Option<&str>,
        path: &str,
        original_path: Option<&str>,
        cancellation: &impl Execution,
    ) -> Result<String> {
        let mut paths = vec![path];
        if let Some(original) = original_path {
            paths.push(original);
        }
        let output = self.commit_diff_output(oid, parent, "--patch", &paths, cancellation)?;
        Ok(String::from_utf8_lossy(&output).into_owned())
    }

    pub fn blob(
        &self,
        commit: &str,
        path: &str,
        cancellation: &impl Execution,
    ) -> Result<BlobRead> {
        let oid = commit_oid(commit)?;
        validate_relative(path)?;
        cancellation.check()?;
        self.queries.blob(&self.root, oid, path, cancellation)
    }

    fn git_checked(&self, args: &[&str], cancellation: &impl Execution) -> Result<Vec<u8>> {
        let output = self.git(args, cancellation)?;
        if !output.status.success() {
            bail!(
                "git {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(output.stdout)
    }

    fn commit_parent(&self, oid: &str, cancellation: &impl Execution) -> Result<Option<String>> {
        self.queries.commit_parent(&self.root, oid, cancellation)
    }

    fn commit_diff_output(
        &self,
        oid: &str,
        parent: Option<&str>,
        format: &str,
        paths: &[&str],
        cancellation: &impl Execution,
    ) -> Result<Vec<u8>> {
        let mut args = vec!["--literal-pathspecs"];
        if let Some(parent) = parent {
            args.extend(["diff", parent, oid]);
        } else {
            args.extend(["diff-tree", "--root", "--no-commit-id", "-r", oid]);
        }
        args.extend([
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--no-relative",
            "-M",
            "-z",
            format,
            "--",
        ]);
        args.extend_from_slice(paths);
        self.git_checked(&args, cancellation)
    }

    fn path(&self, relative: &str) -> Result<PathBuf> {
        self.file_system
            .workspace_path(&self.root, Path::new(relative))
    }

    fn git(&self, args: &[&str], cancellation: &impl Execution) -> Result<std::process::Output> {
        let mut command = self.git_command();
        command.args(args);
        cancellation
            .output(&command)
            .with_context(|| format!("run git {}", args.join(" ")))
    }

    fn git_command(&self) -> ProcessSpec {
        let mut command = ProcessSpec::new("git");
        command
            .arg("--no-pager")
            .args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.untrackedCache=false",
                "-c",
                "diff.suppressBlankEmpty=false",
            ])
            .current_dir(&self.root)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0");
        command
    }

    fn git_filter_drivers(
        &self,
        cancellation: &impl Execution,
    ) -> Result<HashMap<String, GitFilterDriver>> {
        let mut filters = ProcessSpec::new("git");
        filters
            .args([
                "config",
                "--null",
                "--get-regexp",
                r"^filter\..*\.(clean|smudge|process|required)$",
            ])
            .current_dir(&self.root);
        let filters = cancellation
            .output(&filters)
            .context("cannot read git filter configuration")?;

        if !filters.status.success() && filters.status.code() != Some(1) {
            bail!(
                "cannot read git filter configuration: {}",
                String::from_utf8_lossy(&filters.stderr).trim()
            );
        }

        let mut drivers = HashMap::<_, GitFilterDriver>::new();
        for entry in filters
            .stdout
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
        {
            let mut fields = entry.splitn(2, |&byte| byte == b'\n');
            let key = std::str::from_utf8(fields.next().context("missing git filter key")?)?;
            let (name, operation) = key
                .strip_prefix("filter.")
                .and_then(|key| key.rsplit_once('.'))
                .context("invalid git filter key")?;
            let has_command = fields.next().is_some_and(|value| !value.is_empty());
            let driver = drivers.entry(name.to_owned()).or_default();
            match operation {
                "clean" => driver.clean = has_command,
                "process" => driver.process = Some(has_command),
                _ => {}
            }
        }
        Ok(drivers)
    }

    fn git_worktree_command(&self, cancellation: &impl Execution) -> Result<ProcessSpec> {
        let mut command = self.git_command();

        // Diff's --no-textconv does not disable working-tree clean filters.
        for driver in self.git_filter_drivers(cancellation)?.into_keys() {
            for operation in ["clean", "smudge", "process"] {
                command
                    .arg("-c")
                    .arg(format!("filter.{driver}.{operation}="));
            }

            command
                .arg("-c")
                .arg(format!("filter.{driver}.required=false"));
        }

        Ok(command)
    }

    fn git_worktree(
        &self,
        args: &[&str],
        cancellation: &impl Execution,
    ) -> Result<std::process::Output> {
        let mut command = self.git_worktree_command(cancellation)?;
        command.args(args);
        cancellation
            .output(&command)
            .with_context(|| format!("run git {}", args.join(" ")))
    }

    fn worktree_root(&self, cancellation: &impl Execution) -> Result<PathBuf> {
        let top = self
            .git(&["rev-parse", "--show-toplevel"], cancellation)
            .context("locate Git working tree")?;

        if !top.status.success() {
            bail!(
                "locate Git working tree: {}",
                String::from_utf8_lossy(&top.stderr).trim()
            );
        }

        Ok(PathBuf::from(
            String::from_utf8(top.stdout)?
                .strip_suffix('\n')
                .context("invalid git root output")?,
        ))
    }

    fn worktree_changes(
        &self,
        submodules: SubmoduleStatus,
        cancellation: &impl Execution,
    ) -> Result<(Vec<GitEntry>, Vec<SkippedGitEntry>)> {
        let top = self.worktree_root(cancellation)?;
        self.status_entries(&top, submodules, UntrackedFiles::All, cancellation)
    }

    pub fn worktree_snapshot(&self, cancellation: &impl Execution) -> Result<GitWorktreeSnapshot> {
        let scan = GitStatusRevision::next();
        let worktree = self.worktree_root(cancellation)?;
        let (entries, skipped) = self.status_entries(
            &worktree,
            SubmoduleStatus::IgnoreAll,
            UntrackedFiles::All,
            cancellation,
        )?;
        cancellation.check()?;
        Ok(GitWorktreeSnapshot {
            worktree,
            workspace: self.root.clone(),
            scan,
            entries,
            path_warning: path_warning(skipped.len()),
            line_counts: GitLineCountPhase::Pending,
        })
    }

    pub fn worktree_status(
        &self,
        cancellation: &impl Execution,
        progress: impl FnOnce(&GitWorktreeSnapshot),
    ) -> Result<WorktreeStatus> {
        let snapshot = self.worktree_snapshot(cancellation)?;
        progress(&snapshot);
        self.count_worktree_snapshot(snapshot, cancellation)
    }

    pub fn count_worktree_snapshot(
        &self,
        mut snapshot: GitWorktreeSnapshot,
        cancellation: &impl Execution,
    ) -> Result<WorktreeStatus> {
        anyhow::ensure!(
            snapshot.workspace == self.root,
            "Git status belongs to another workspace"
        );
        let counts = self
            .queries
            .worktree_counts(&snapshot, cancellation)
            .context("count changed lines in working tree");
        cancellation.check()?;
        snapshot.line_counts = GitLineCountPhase::Complete;
        let mut counts = match counts {
            Ok(counts) => counts,
            Err(error) => {
                snapshot.line_counts = GitLineCountPhase::Failed;
                return Ok(WorktreeStatus {
                    snapshot,
                    line_count_error: Some(error),
                });
            }
        };
        for entry in &mut snapshot.entries {
            cancellation.check()?;
            entry.line_stats = counts.remove(&entry.path).unwrap_or_else(|| {
                if entry.status == WorktreeEntryStatus::Untracked {
                    None
                } else {
                    Some(LineStats {
                        additions: 0,
                        deletions: 0,
                    })
                }
            });
        }
        Ok(WorktreeStatus {
            snapshot,
            line_count_error: None,
        })
    }

    pub fn status_with_progress(
        &self,
        cancellation: &impl Execution,
        progress: impl FnOnce(&[GitEntry]),
    ) -> Result<Vec<GitEntry>> {
        let WorktreeStatus {
            snapshot,
            line_count_error,
        } = self.worktree_status(cancellation, |snapshot| progress(&snapshot.entries))?;
        match line_count_error {
            Some(error) => Err(error),
            None => Ok(snapshot.entries),
        }
    }

    pub fn status(&self, cancellation: &impl Execution) -> Result<Vec<GitEntry>> {
        self.status_with_progress(cancellation, |_| {})
    }

    pub fn decorations(
        &self,
        cancellation: &impl Execution,
    ) -> Result<(Vec<GitDecoration>, Option<String>)> {
        cancellation.check()?;
        let Some(location) = self.queries.discover(&self.root)? else {
            return Ok((Vec::new(), None));
        };
        let (entries, skipped) = self.status_entries(
            &location.worktree,
            SubmoduleStatus::IgnoreAll,
            UntrackedFiles::All,
            cancellation,
        )?;
        let decorations = entries
            .into_iter()
            .map(|entry| GitDecoration {
                status: entry.file_status(),
                staging_status: entry.staging_status(),
                path: entry.path,
                original_path: entry.original_path,
            })
            .collect();
        Ok((decorations, path_warning(skipped.len())))
    }

    fn status_entries(
        &self,
        top: &Path,
        submodules: SubmoduleStatus,
        untracked: UntrackedFiles,
        cancellation: &impl Execution,
    ) -> Result<(Vec<GitEntry>, Vec<SkippedGitEntry>)> {
        let top = self.file_system.canonicalize(top)?;
        // Compare native directory identities, then keep porcelain paths in Git's
        // slash-separated form, including on Windows with verbatim root paths.
        let prefix = self
            .root
            .strip_prefix(&top)?
            .to_str()
            .context("Git workspace path is not UTF-8")?;
        let mut prefix = zess_platform::slash_separated_path(prefix);
        if !prefix.is_empty() {
            prefix.push('/');
        }
        let output = self.git_worktree(
            &[
                "status",
                "--porcelain=v1",
                "-z",
                match untracked {
                    UntrackedFiles::All => "--untracked-files=all",
                    UntrackedFiles::None => "--untracked-files=no",
                },
                match submodules {
                    SubmoduleStatus::IgnoreAll => "--ignore-submodules=all",
                    SubmoduleStatus::IgnoreDirty => "--ignore-submodules=dirty",
                },
                "--",
                ".",
            ],
            cancellation,
        )?;

        if !output.status.success() {
            return Err(anyhow::anyhow!(
                String::from_utf8_lossy(&output.stderr).trim().to_owned()
            ))
            .with_context(|| format!("read Git status in {}", self.root.display()));
        }

        let mut records = output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|record| !record.is_empty());
        let mut entries = Vec::new();
        let mut skipped = Vec::new();

        while let Some(record) = records.next() {
            cancellation.check()?;

            if record.len() < 4 || record[2] != b' ' {
                bail!("invalid git status record");
            }

            let status = WorktreeEntryStatus::from_porcelain(record[0], record[1])?;
            let original = if status.has_original_path() {
                Some(
                    records
                        .next()
                        .context("missing Git rename or copy source")?,
                )
            } else {
                None
            };
            let Some(path) = record[3..].strip_prefix(prefix.as_bytes()) else {
                continue;
            };
            let original = original.and_then(|path| path.strip_prefix(prefix.as_bytes()));
            let (Ok(path), Ok(original)) = (
                std::str::from_utf8(path),
                original.map(std::str::from_utf8).transpose(),
            ) else {
                skipped.push(SkippedGitEntry {
                    path: path.to_vec(),
                    original: original.map(<[u8]>::to_vec),
                    status,
                });
                continue;
            };

            entries.push(GitEntry {
                path: path.into(),
                original_path: original.map(str::to_owned),
                status,
                line_stats: None,
            });
        }

        if matches!(untracked, UntrackedFiles::All) {
            self.pair_worktree_renames(&mut entries, cancellation)?;
        }
        Ok((entries, skipped))
    }

    fn pair_worktree_renames(
        &self,
        entries: &mut Vec<GitEntry>,
        cancellation: &impl Execution,
    ) -> Result<()> {
        // GitEntry has one source path. Only collapse pairs with no independent
        // staged change at either end, so selecting a side stays unambiguous.
        let mut deleted = HashSet::new();
        let mut untracked = HashSet::new();
        for entry in &*entries {
            match entry.status {
                WorktreeEntryStatus::Tracked {
                    index: TrackedChange::Unmodified,
                    worktree: TrackedChange::Deleted,
                } => {
                    deleted.insert(entry.path.as_str());
                }
                WorktreeEntryStatus::Untracked => {
                    untracked.insert(entry.path.as_str());
                }
                _ => {}
            }
        }
        // A staged deletion and a recreated untracked file can share a path.
        for entry in &*entries {
            if entry.has_changes(DiffSide::Staged) {
                untracked.remove(entry.path.as_str());
            }
        }
        if deleted.is_empty() || untracked.is_empty() {
            return Ok(());
        }
        let candidates = deleted
            .iter()
            .chain(&untracked)
            .copied()
            .collect::<Vec<_>>();
        let pairs = self
            .queries
            .worktree_renames(&self.root, &candidates, cancellation)?;
        let mut sources = HashMap::new();
        for (old, new) in pairs {
            if deleted.contains(old.as_str()) && untracked.contains(new.as_str()) {
                sources.insert(new, old);
            }
        }
        let removed = sources.values().collect::<HashSet<_>>();
        entries.retain(|entry| !removed.contains(&entry.path));
        for entry in entries {
            if let Some(original) = sources.remove(&entry.path) {
                entry.original_path = Some(original);
                entry.status = WorktreeEntryStatus::Tracked {
                    index: TrackedChange::Unmodified,
                    worktree: TrackedChange::Renamed,
                };
            }
        }
        Ok(())
    }

    pub fn diff(
        &self,
        relative: &str,
        original: Option<&str>,
        side: Option<DiffSide>,
        cancellation: &impl Execution,
    ) -> Result<String> {
        self.path(relative)?;

        let tracked = self.git(
            &["--literal-pathspecs", "ls-files", "-z", "--", relative],
            cancellation,
        )?;

        if !tracked.status.success() {
            bail!("{}", String::from_utf8_lossy(&tracked.stderr).trim());
        }

        let committed = self.git(
            &[
                "--literal-pathspecs",
                "ls-tree",
                "-z",
                "HEAD",
                "--",
                relative,
            ],
            cancellation,
        )?;
        let mut diff_args = vec![
            "--literal-pathspecs",
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--ignore-submodules=all",
            "--relative",
            "--no-color",
            if side != Some(DiffSide::Unstaged) && original.is_some() {
                "--find-renames"
            } else {
                "--no-renames"
            },
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--unified=3",
            "--output-indicator-new=+",
            "--output-indicator-old=-",
            "--output-indicator-context= ",
            "--",
            relative,
        ];
        match side {
            Some(DiffSide::Staged) => diff_args.insert(5, "--cached"),
            Some(DiffSide::Unstaged) => {}
            None => diff_args.insert(5, "HEAD"),
        }

        if let Some(original) = original {
            self.path(original)?;
            diff_args.push(original);
        }

        if tracked.stdout.is_empty()
            && committed.stdout.is_empty()
            && side != Some(DiffSide::Staged)
        {
            if let Some(original) = original {
                return self.queries.worktree_rename_patch(
                    &self.root,
                    original,
                    relative,
                    cancellation,
                );
            }
            return self.untracked_diff(relative, cancellation);
        }

        let output = self.git_worktree(&diff_args, cancellation)?;
        if output.status.success() {
            return String::from_utf8(output.stdout)
                .context("partial staging requires a UTF-8 patch");
        }

        let staged = self.git_worktree(
            &[
                "--literal-pathspecs",
                "diff",
                "--cached",
                "--ignore-submodules=all",
                "--no-ext-diff",
                "--no-textconv",
                "--",
                relative,
            ],
            cancellation,
        )?;
        let unstaged = self.git_worktree(
            &[
                "--literal-pathspecs",
                "diff",
                "--ignore-submodules=all",
                "--no-ext-diff",
                "--no-textconv",
                "--",
                relative,
            ],
            cancellation,
        )?;

        if !staged.status.success() || !unstaged.status.success() {
            bail!(
                "cannot read git diff: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }

        Ok(format!(
            "{}{}",
            String::from_utf8_lossy(&staged.stdout),
            String::from_utf8_lossy(&unstaged.stdout)
        ))
    }

    fn untracked_diff(&self, relative: &str, cancellation: &impl Execution) -> Result<String> {
        let output = self.git_worktree(
            &[
                "diff",
                "--no-index",
                "--no-color",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "--unified=3",
                "--output-indicator-new=+",
                "--output-indicator-old=-",
                "--output-indicator-context= ",
                "--no-ext-diff",
                "--no-textconv",
                "--",
                "/dev/null",
                relative,
            ],
            cancellation,
        )?;

        // --no-index exits with 1 when the paths differ.
        if !output.status.success() && output.status.code() != Some(1) {
            bail!(
                "cannot read untracked diff: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }

        String::from_utf8(output.stdout).context("partial staging requires a UTF-8 patch")
    }

    pub fn diff_colors(&self, cancellation: &impl Execution) -> Result<DiffColors> {
        let mut command = ProcessSpec::new("git");
        command
            .args([
                "--no-pager",
                "config",
                "--null",
                "--type=color",
                "--get-regexp",
                r"^color\.diff\.(new|old)$",
            ])
            .current_dir(&self.root);
        let output = cancellation
            .output(&command)
            .context("cannot read Git diff colors")?;
        if !output.status.success() && output.status.code() != Some(1) {
            bail!(
                "cannot read Git diff colors: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let mut colors = DiffColors {
            added: None,
            deleted: None,
        };
        for record in output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|record| !record.is_empty())
        {
            let separator = record
                .iter()
                .position(|byte| *byte == b'\n')
                .context("invalid Git color record")?;
            let style = Some(record[separator + 1..].to_vec());
            match &record[..separator] {
                b"color.diff.new" => colors.added = style,
                b"color.diff.old" => colors.deleted = style,
                _ => bail!("unexpected Git color key"),
            }
        }
        cancellation.check()?;
        Ok(colors)
    }
}

fn commit_oid(value: &str) -> Result<&str> {
    if !matches!(value.len(), 40 | 64) || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("commit must be a full object ID");
    }
    Ok(value)
}

fn validate_relative(relative: &str) -> Result<()> {
    if Path::new(relative)
        .components()
        .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
    {
        bail!("path must remain relative to the workspace");
    }
    Ok(())
}

struct WorktreeDirectories {
    root: PathBuf,
    git: PathBuf,
    common: Option<PathBuf>,
}

impl WorktreeDirectories {
    fn verify_common_directory(&self, filesystem: &dyn FileSystem, actual: &Path) -> Result<()> {
        let expected = self.common.as_deref().unwrap_or(&self.git);
        if actual != expected && filesystem.canonicalize(actual)? != expected {
            bail!(
                "Git common directory resolved to {}, expected {}",
                actual.display(),
                expected.display()
            );
        }
        Ok(())
    }
}

fn resolve_worktree_directories(
    worktree: &Path,
    marker: PathBuf,
    gitfile: bool,
    file_system: &dyn FileSystem,
) -> Result<WorktreeDirectories> {
    let directory = if gitfile {
        let marker_text = file_system
            .read_to_string(&marker)
            .with_context(|| format!("cannot read Git directory from {}", marker.display()))?;
        let directory = marker_text
            .trim_end_matches(['\r', '\n'])
            .strip_prefix("gitdir: ")
            .with_context(|| format!("invalid Git directory file: {}", marker.display()))?;
        worktree.join(directory)
    } else {
        marker
    };
    let directory = file_system
        .canonicalize(&directory)
        .with_context(|| format!("cannot open Git directory for {}", worktree.display()))?;
    let common_file = directory.join("commondir");
    let common = match file_system.read_to_string(&common_file) {
        Ok(common) => Some(
            file_system
                .canonicalize(&directory.join(common.trim_end_matches(['\r', '\n'])))
                .with_context(|| {
                    format!(
                        "cannot open Git common directory for {}",
                        worktree.display()
                    )
                })?,
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error).with_context(|| format!("cannot read {}", common_file.display()));
        }
    };
    Ok(WorktreeDirectories {
        root: worktree.to_owned(),
        git: directory,
        common,
    })
}

pub fn metadata_directories_with_file_system(
    root: &Path,
    file_system: &dyn FileSystem,
) -> Result<Vec<PathBuf>> {
    for ancestor in root.ancestors() {
        let marker = ancestor.join(".git");
        let metadata = match file_system.metadata(&marker) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("cannot inspect {}", marker.display()));
            }
        };
        let directories =
            resolve_worktree_directories(ancestor, marker, !metadata.is_dir(), file_system)?;
        let mut paths = vec![directories.git];
        paths.extend(directories.common);
        return Ok(paths);
    }
    Ok(Vec::new())
}

pub fn metadata_directories(root: &Path) -> Result<Vec<PathBuf>> {
    metadata_directories_with_file_system(root, &NativeFileSystem)
}
