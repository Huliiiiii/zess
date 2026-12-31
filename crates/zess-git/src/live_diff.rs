use std::{
    collections::BTreeMap,
    hash::{DefaultHasher, Hash, Hasher},
    io::ErrorKind,
    ops::Range,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use imara_diff::{Algorithm, Diff, InternedInput};
use serde::{Deserialize, Serialize};

use crate::{
    BlobRead, ComparisonContent, Execution, GitWorktreeSnapshot, Repository, SubmoduleStatus,
    TrackedChange, UntrackedFiles, WorktreeEntryStatus, commit_oid, git_query_output,
};

mod project;
pub use project::ProjectEdit;

#[cfg(test)]
mod tests;

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub(super) struct IndexEntry {
    mode: String,
    pub(super) oid: String,
}

#[derive(Debug)]
pub struct UnsupportedIndexEntry;

impl std::fmt::Display for UnsupportedIndexEntry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Git file is not a regular file")
    }
}

impl std::error::Error for UnsupportedIndexEntry {}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct IndexIdentity {
    index: PathBuf,
    path: String,
    /// Workspace-relative source of an unstaged move. The entry then belongs to
    /// this source and the destination must be absent from the Index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rename_from: Option<String>,
    entry: Option<IndexEntry>,
}

impl IndexIdentity {
    pub fn rename_from(&self) -> Option<&str> {
        self.rename_from.as_deref()
    }

    pub fn blob_oid(&self) -> Option<&str> {
        self.entry.as_ref().map(|entry| entry.oid.as_str())
    }
}

pub struct GitIndexVersion {
    pub path: PathBuf,
    contents: Option<(u64, std::time::SystemTime)>,
}

impl GitIndexVersion {
    fn read(path: PathBuf, filesystem: &dyn zess_platform::FileSystem) -> std::io::Result<Self> {
        let contents = match filesystem.metadata(&path) {
            Ok(metadata) => {
                let mut hash = DefaultHasher::new();
                filesystem.read(&path)?.hash(&mut hash);
                Some((hash.finish(), metadata.modified()?))
            }
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        Ok(Self { path, contents })
    }

    pub fn matches(&self, filesystem: &dyn zess_platform::FileSystem) -> bool {
        Self::read(self.path.clone(), filesystem)
            .is_ok_and(|current| current.contents == self.contents)
    }
}

pub struct GitIndexInventory {
    root: PathBuf,
    version: GitIndexVersion,
    entries: BTreeMap<Vec<u8>, Vec<Vec<u8>>>,
}

/// Directory prefix for private copies used while replacing the public Index.
pub const INDEX_STAGING_PREFIX: &str = "zess-index-";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct IndexSnapshot {
    pub index: IndexIdentity,
    pub text: String,
    /// None if HEAD could not be compared to this Index entry.
    pub staged: Option<StagedLines>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StagedLines {
    pub changes: Vec<LineChange>,
    pub last_row: usize,
    pub filtered_head: Option<Box<FilteredHead>>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FilteredHead {
    pub oid: String,
    pub text: String,
}

impl StagedLines {
    pub fn compare(head: &str, index: &str) -> Self {
        Self {
            changes: if head == index {
                Vec::new()
            } else {
                compare_lines(head, index)
            },
            last_row: index.matches('\n').count(),
            filtered_head: None,
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct LineChange {
    pub original: Range<usize>,
    pub modified: Range<usize>,
}

impl LineChange {
    /// Maps removed lines to the start of their change in the modified document.
    pub fn map_old_line<'a>(changes: impl IntoIterator<Item = &'a Self>, line: usize) -> usize {
        let mut mapped = line;
        for change in changes {
            if line < change.original.start {
                break;
            }
            if change.original.contains(&line) {
                return change.modified.start;
            }
            mapped = change.modified.end + (line - change.original.end);
        }
        mapped
    }

    pub fn modified_rows(&self, last_row: usize) -> Range<usize> {
        if self.modified.is_empty() {
            let anchor = self.modified.start.min(last_row);
            anchor..anchor + 1
        } else {
            self.modified.clone()
        }
    }
}

pub fn compare_lines(original: &str, modified: &str) -> Vec<LineChange> {
    let input = InternedInput::new(original, modified);
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);
    diff.hunks()
        .map(|hunk| LineChange {
            original: hunk.before.start as usize..hunk.before.end as usize,
            modified: hunk.after.start as usize..hunk.after.end as usize,
        })
        .collect()
}

pub fn stage_changes(original: &str, modified: &str, changes: &[LineChange]) -> Result<String> {
    ensure!(!changes.is_empty(), "No Git changes selected");
    let hunks = compare_lines(original, modified);
    for change in changes {
        let end = hunks.partition_point(|hunk| {
            hunk.original.start <= change.original.start
                && hunk.modified.start <= change.modified.start
        });
        ensure!(
            hunks[..end]
                .last()
                .is_some_and(|hunk| change.original.end <= hunk.original.end
                    && change.modified.end <= hunk.modified.end),
            "Selected lines fall outside the current Git changes"
        );
    }
    apply_changes(
        original,
        modified,
        changes
            .iter()
            .map(|change| (&change.original, &change.modified)),
    )
}

fn restore_ranges(original: &str, modified: &str, ranges: &[LineChange]) -> Result<String> {
    apply_changes(
        modified,
        original,
        ranges
            .iter()
            .map(|change| (&change.modified, &change.original)),
    )
}

fn apply_changes<'a>(
    before: &str,
    after: &str,
    changes: impl Iterator<Item = (&'a Range<usize>, &'a Range<usize>)>,
) -> Result<String> {
    let original = before.split_inclusive('\n').collect::<Vec<_>>();
    let modified = after.split_inclusive('\n').collect::<Vec<_>>();
    let mut result = String::new();
    let separator = if before.contains("\r\n") || after.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut append = |lines: &[&str]| {
        if !lines.is_empty() && !result.is_empty() && !result.ends_with('\n') {
            result.push_str(separator);
        }
        result.extend(lines.iter().copied());
    };
    let mut original_end = 0;
    let mut modified_end = 0;
    for (old, new) in changes {
        ensure!(
            original_end <= old.start
                && old.start <= old.end
                && old.end <= original.len()
                && modified_end <= new.start
                && new.start <= new.end
                && new.end <= modified.len()
                && !(old.is_empty() && new.is_empty()),
            "Invalid Git change ranges"
        );
        append(&original[original_end..old.start]);
        append(&modified[new.clone()]);
        original_end = old.end;
        modified_end = new.end;
    }
    append(&original[original_end..]);
    ensure!(result != before, "No Git changes selected");
    Ok(result)
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeletionSelection {
    File,
    Lines(Vec<LineChange>),
}

struct DocumentStagePlan {
    root: PathBuf,
    expected: IndexIdentity,
    staged: String,
    mode: String,
}

/// The Index text in worktree form, before Git classifies renames.
pub struct FilteredIndexEntry {
    root: PathBuf,
    index: IndexIdentity,
    text: String,
}

impl FilteredIndexEntry {
    /// Use the inventory read after this write, or let Git classify the path on demand.
    pub fn snapshot(
        self,
        repository: &Repository,
        inventory: Option<&GitWorktreeSnapshot>,
        execution: &impl Execution,
    ) -> IndexSnapshot {
        let Self { root, index, text } = self;
        let staged = repository
            .staged_lines(&root, &index, &text, inventory, execution)
            .ok();
        IndexSnapshot {
            index,
            text,
            staged,
        }
    }
}

struct IndexLock<'a> {
    repository: &'a Repository,
    path: PathBuf,
    published: bool,
}

impl Drop for IndexLock<'_> {
    fn drop(&mut self) {
        if !self.published {
            let _ = self.repository.file_system.remove_file(&self.path);
        }
    }
}

pub(super) fn parse_index_entry(path: &str, bytes: &[u8]) -> Result<Option<IndexEntry>> {
    let mut entry = None;
    for line in bytes
        .split(|&byte| byte == 0)
        .filter(|line| !line.is_empty())
    {
        let (fields, found_path) = std::str::from_utf8(line)?
            .split_once('\t')
            .context("invalid Git index entry")?;
        ensure!(path == found_path, "expected a Git file at {path}");
        let mut fields = fields.split(' ');
        let mode = fields.next().context("missing Git index mode")?;
        let oid = fields.next().context("missing Git index object ID")?;
        ensure!(
            fields.next() == Some("0") && entry.is_none(),
            "Git file has unresolved conflicts"
        );
        ensure!(matches!(mode, "100644" | "100755"), UnsupportedIndexEntry);
        commit_oid(oid)?;
        entry = Some(IndexEntry {
            mode: mode.into(),
            oid: oid.into(),
        });
    }
    Ok(entry)
}

impl Repository {
    fn index_location(
        &self,
        document: &Path,
        execution: &impl Execution,
    ) -> Result<(PathBuf, PathBuf, String)> {
        let root = self.git_checked(&["rev-parse", "--show-toplevel"], execution)?;
        let root = PathBuf::from(
            std::str::from_utf8(&root)?
                .strip_suffix('\n')
                .context("invalid Git worktree path")?,
        );
        let root = self.file_system.canonicalize(&root)?;
        let index = self.index_path(execution)?;
        let path = Self::index_relative_path(&root, document)?;
        Ok((root, index, path))
    }

    fn index_relative_path(root: &Path, document: &Path) -> Result<String> {
        let path = document
            .strip_prefix(root)
            .context("document is outside the Git worktree")?;
        ensure!(
            path.components()
                .all(|part| matches!(part, std::path::Component::Normal(_)))
                && !path.as_os_str().is_empty(),
            "invalid Git document path"
        );
        let path = path
            .to_str()
            .context("Git document path is not UTF-8")?
            .replace(std::path::MAIN_SEPARATOR, "/");
        Ok(path)
    }

    fn index_path(&self, execution: &impl Execution) -> Result<PathBuf> {
        let index = self.git_checked(
            &["rev-parse", "--path-format=absolute", "--git-path", "index"],
            execution,
        )?;
        let index = PathBuf::from(
            std::str::from_utf8(&index)?
                .strip_suffix('\n')
                .context("invalid Git index path")?,
        );
        Ok(match self.file_system.canonicalize(&index) {
            Ok(index) => index,
            Err(error) if error.kind() == ErrorKind::NotFound => self
                .file_system
                .canonicalize(index.parent().context("Git index has no parent")?)?
                .join(index.file_name().context("Git index has no file name")?),
            Err(error) => return Err(error).context("resolve Git index"),
        })
    }

    fn git_index_inventory_at(
        &self,
        root: PathBuf,
        index: PathBuf,
        execution: &impl Execution,
    ) -> Result<GitIndexInventory> {
        let version = GitIndexVersion::read(index, self.file_system.as_ref())?;
        let command = self.live_diff_command(&root, &version.path, &["ls-files", "--stage", "-z"]);
        let output = execution.output(&command)?;
        ensure!(
            output.status.success(),
            "could not verify Git index contents"
        );
        let mut entries = BTreeMap::<_, Vec<_>>::new();
        for item in output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|item| !item.is_empty())
        {
            let split = item
                .iter()
                .position(|byte| *byte == b'\t')
                .context("invalid Git index entry")?;
            let path = item[split + 1..].to_vec();
            entries
                .entry(path)
                .or_default()
                .push(item[..split].to_vec());
        }
        ensure!(
            version.matches(self.file_system.as_ref()),
            "Git index changed during verification"
        );
        Ok(GitIndexInventory {
            root,
            version,
            entries,
        })
    }

    pub fn git_index_inventory(&self, execution: &impl Execution) -> Result<GitIndexInventory> {
        self.git_index_inventory_at(
            self.worktree_root(execution)?,
            self.index_path(execution)?,
            execution,
        )
    }

    pub fn verify_written_index(
        &self,
        before: GitIndexInventory,
        affected: &[String],
        execution: &impl Execution,
    ) -> Result<GitIndexVersion> {
        let after = self.git_index_inventory_at(before.root, before.version.path, execution)?;
        let worktree = self.file_system.canonicalize(&after.root)?;
        let prefix = self.root.strip_prefix(worktree)?;
        let prefix = zess_platform::slash_separated_path(
            prefix.to_str().context("invalid Git workspace path")?,
        );
        let covered = |path: &[u8]| {
            let Ok(path) = std::str::from_utf8(path) else {
                return false;
            };
            let path = if prefix.is_empty() {
                Some(path)
            } else {
                path.strip_prefix(prefix.as_str())
                    .and_then(|path| path.strip_prefix('/'))
            };
            path.is_some_and(|path| affected.iter().any(|known| known == path))
        };
        ensure!(
            before
                .entries
                .iter()
                .all(|(path, value)| after.entries.get(path) == Some(value) || covered(path))
                && after
                    .entries
                    .keys()
                    .all(|path| before.entries.contains_key(path) || covered(path)),
            "Git index changed outside the written paths"
        );
        Ok(after.version)
    }

    fn live_diff_command(
        &self,
        root: &Path,
        index: &Path,
        args: &[&str],
    ) -> zess_platform::ProcessSpec {
        let mut command = self.git_command();
        command
            .current_dir(root)
            .env("GIT_INDEX_FILE", index)
            .args(args);
        command
    }

    fn read_index_entry(
        &self,
        root: &Path,
        index: &Path,
        path: &str,
        execution: &impl Execution,
    ) -> Result<Option<IndexEntry>> {
        let command = self.live_diff_command(
            root,
            index,
            &[
                "--literal-pathspecs",
                "ls-files",
                "--stage",
                "-z",
                "--",
                path,
            ],
        );
        let output = execution.output(&command)?;
        ensure!(
            output.status.success(),
            "git ls-files: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        parse_index_entry(path, &output.stdout)
    }

    fn filtered_index_text(
        &self,
        root: &Path,
        index: &IndexIdentity,
        execution: &impl Execution,
    ) -> Result<ComparisonContent<String>> {
        let Some(entry) = &index.entry else {
            return Ok(ComparisonContent::Text(String::new()));
        };
        self.filtered_blob_text(root, index, &entry.oid, execution)
    }

    fn filtered_blob_text(
        &self,
        root: &Path,
        index: &IndexIdentity,
        oid: &str,
        execution: &impl Execution,
    ) -> Result<ComparisonContent<String>> {
        let command = self.live_diff_command(
            root,
            &index.index,
            &[
                "cat-file",
                "--filters",
                &format!("--path={}", index.path),
                oid,
            ],
        );
        let output = execution.output(&command)?;
        ensure!(
            output.status.success(),
            "git cat-file: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(ComparisonContent::from_bytes(output.stdout))
    }

    fn staged_head_blob(
        &self,
        root: &Path,
        index: &IndexIdentity,
        inventory: Option<&GitWorktreeSnapshot>,
        execution: &impl Execution,
    ) -> Result<BlobRead> {
        let Some(head) = self.head_oid(execution)? else {
            return Ok(BlobRead::Missing);
        };
        if let Some(original) = index.rename_from() {
            return self.blob(&head, original, execution);
        }
        let source = self.queries.blob(root, &head, &index.path, execution)?;
        if !matches!(source, BlobRead::Missing) || index.entry.is_none() {
            return Ok(source);
        }

        // Git needs both sides in the pathspec to recognize a rename.
        let scanned;
        let entries = if let Some(inventory) = inventory {
            &inventory.entries
        } else {
            scanned = self
                .status_entries(
                    root,
                    SubmoduleStatus::IgnoreAll,
                    UntrackedFiles::None,
                    execution,
                )?
                .0;
            &scanned
        };
        let document = root.join(&index.path);
        let relative = document
            .strip_prefix(&self.root)?
            .to_str()
            .context("Git path is not UTF-8")?;
        let path = zess_platform::slash_separated_path(relative);
        let entry = entries
            .iter()
            .find(|entry| entry.path == path)
            .context("missing staged path in Git status")?;
        match entry.status {
            WorktreeEntryStatus::Tracked {
                index: TrackedChange::Added,
                ..
            } => Ok(BlobRead::Missing),
            WorktreeEntryStatus::Tracked {
                index: TrackedChange::Renamed | TrackedChange::Copied,
                ..
            } => {
                let original = entry
                    .original_path
                    .as_deref()
                    .context("missing staged source path")?;
                let source = self.blob(&head, original, execution)?;
                ensure!(
                    !matches!(source, BlobRead::Missing),
                    "missing staged source in HEAD"
                );
                Ok(source)
            }
            _ => bail!("Git status does not identify an added or renamed file"),
        }
    }

    fn staged_lines(
        &self,
        root: &Path,
        index: &IndexIdentity,
        text: &str,
        inventory: Option<&GitWorktreeSnapshot>,
        execution: &impl Execution,
    ) -> Result<StagedLines> {
        // Worktree filters such as CRLF expansion can exceed the limit for an in-budget blob.
        if text.len() > crate::staged_diff::INDEX_BLOB_LIMIT
            && let Some(entry) = &index.entry
        {
            self.check_index_blob_size(&entry.oid, execution)?;
        }
        let source = self.staged_head_blob(root, index, inventory, execution)?;
        let blob = match source {
            BlobRead::File(blob) => blob,
            BlobRead::Missing => return Ok(StagedLines::compare("", text)),
            BlobRead::UnsupportedObject => bail!(UnsupportedIndexEntry),
            BlobRead::TooLarge => bail!("HEAD exceeds the comparison size limit"),
        };
        if index
            .entry
            .as_ref()
            .is_some_and(|entry| entry.oid == blob.oid)
        {
            return Ok(StagedLines::compare(text, text));
        }
        let ComparisonContent::Text(original) =
            self.filtered_blob_text(root, index, &blob.oid, execution)?
        else {
            bail!("HEAD file is binary");
        };
        let mut lines = StagedLines::compare(&original, text);
        if original.as_bytes() != blob.bytes.as_slice() {
            lines.filtered_head = Some(Box::new(FilteredHead {
                oid: blob.oid,
                text: original,
            }));
        }
        Ok(lines)
    }

    fn snapshot_of_index_entry(
        &self,
        root: PathBuf,
        index: IndexIdentity,
        execution: &impl Execution,
    ) -> Result<ComparisonContent<IndexSnapshot>> {
        Ok(match self.filtered_index_text(&root, &index, execution)? {
            ComparisonContent::Text(text) => {
                let entry = FilteredIndexEntry { root, index, text };
                ComparisonContent::Text(entry.snapshot(self, None, execution))
            }
            ComparisonContent::Binary => ComparisonContent::Binary,
        })
    }

    fn document_index(
        &self,
        document: &Path,
        execution: &impl Execution,
    ) -> Result<(PathBuf, IndexIdentity)> {
        let document = self.file_system.canonicalize(document)?;
        let (root, index, path) = self.index_location(&document, execution)?;
        let entry = self.read_index_entry(&root, &index, &path, execution)?;
        Ok((
            root,
            IndexIdentity {
                index,
                path,
                rename_from: None,
                entry,
            },
        ))
    }

    pub fn index_text(
        &self,
        document: &Path,
        execution: &impl Execution,
    ) -> Result<ComparisonContent<String>> {
        let (root, index) = self.document_index(document, execution)?;
        self.filtered_index_text(&root, &index, execution)
    }

    pub fn index_snapshot(
        &self,
        document: &Path,
        execution: &impl Execution,
    ) -> Result<ComparisonContent<IndexSnapshot>> {
        let (root, index) = self.document_index(document, execution)?;
        self.snapshot_of_index_entry(root, index, execution)
    }

    pub fn renamed_index_snapshot(
        &self,
        document: &Path,
        original: &str,
        execution: &impl Execution,
    ) -> Result<ComparisonContent<IndexSnapshot>> {
        let (root, mut index) = self.document_index(document, execution)?;
        // After staging the move, the Index already has the destination.
        // Further worktree edits then compare against that new entry.
        if index.entry.is_none() {
            let source = self.path(original)?;
            self.ensure_worktree_file_deleted(&source)?;
            let path = Self::index_relative_path(&root, &source)?;
            let entry = self
                .read_index_entry(&root, &index.index, &path, execution)?
                .context("Git rename source is no longer in the Index")?;
            index.entry = Some(entry);
            index.rename_from = Some(original.to_owned());
        }
        self.snapshot_of_index_entry(root, index, execution)
    }

    fn ensure_worktree_file_deleted(&self, document: &Path) -> Result<()> {
        let relative = document
            .strip_prefix(&self.root)
            .context("document is outside the Git workspace")?;
        self.file_system.workspace_path(&self.root, relative)?;
        match self.file_system.symlink_metadata(document) {
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).with_context(|| format!("inspect {}", document.display())),
            Ok(_) => bail!("Git file is no longer deleted; refresh the comparison"),
        }
    }

    pub fn deleted_worktree_snapshot(
        &self,
        document: &Path,
        execution: &impl Execution,
    ) -> Result<ComparisonContent<IndexSnapshot>> {
        self.ensure_worktree_file_deleted(document)?;
        let (root, index, path) = self.index_location(document, execution)?;
        let entry = self
            .read_index_entry(&root, &index, &path, execution)?
            .context("Git comparison file is missing from the worktree and Index")?;
        self.snapshot_of_index_entry(
            root,
            IndexIdentity {
                index,
                path,
                rename_from: None,
                entry: Some(entry),
            },
            execution,
        )
    }

    fn stage_mode(
        &self,
        root: &Path,
        index: &IndexIdentity,
        document: &Path,
        execution: &impl Execution,
    ) -> Result<String> {
        if index.rename_from.is_none()
            && let Some(entry) = &index.entry
        {
            return Ok(entry.mode.clone());
        }
        ensure!(
            !self.is_ignored(root, &index.path, execution)?,
            "cannot stage an ignored file"
        );
        let metadata = self.file_system.symlink_metadata(document)?;
        ensure!(metadata.is_file(), "Git file is not a regular file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o100 != 0 {
                let command = self.live_diff_command(
                    root,
                    &index.index,
                    &["config", "--type=bool", "--get", "core.filemode"],
                );
                let output = execution.output(&command)?;
                if git_query_output(output, "git config core.filemode")?.as_deref()
                    != Some(b"false\n")
                {
                    return Ok("100755".into());
                }
            }
        }
        Ok("100644".into())
    }

    fn lock_index(&self, index: &Path) -> Result<IndexLock<'_>> {
        let mut lock = index.as_os_str().to_owned();
        lock.push(".lock");
        let lock = PathBuf::from(lock);
        self.file_system
            .create_new(&lock)
            .context("cannot lock Git index")?;
        Ok(IndexLock {
            repository: self,
            path: lock,
            published: false,
        })
    }

    fn edit_index(
        &self,
        public: &Path,
        deleted: &[PathBuf],
        edit: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<()> {
        let mut lock = self.lock_index(public)?;
        // Hold Git's public lock while updating the alternate index.
        // Start with the current on-disk index to preserve unrelated entries.
        let temporary = tempfile::Builder::new()
            .prefix(INDEX_STAGING_PREFIX)
            .tempdir_in(public.parent().context("Git index has no parent")?)?;
        let index = temporary.path().join("index");
        match self.file_system.copy(public, &index) {
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("copy Git index"),
        }
        edit(&index)?;
        let contents = self.file_system.read(&index)?;
        self.file_system.write(&lock.path, &contents)?;
        for path in deleted {
            self.ensure_worktree_file_deleted(path)?;
        }
        self.file_system.rename(&lock.path, public)?;
        lock.published = true;
        Ok(())
    }

    fn update_stage_zero(
        &self,
        root: &Path,
        index: &Path,
        path: &str,
        entry: Option<&IndexEntry>,
        execution: &impl Execution,
    ) -> Result<()> {
        let arguments: &[&str] = match entry {
            Some(entry) => {
                // --cacheinfo without --replace preserves indexed paths that overlap this path.
                &[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &entry.mode,
                    &entry.oid,
                    path,
                ]
            }
            None => &["update-index", "--force-remove", "--", path],
        };
        let command = self.live_diff_command(root, index, arguments);
        let output = execution.output_mutation(&command, &[])?;
        ensure!(
            output.status.success(),
            "git update-index: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        ensure!(
            self.read_index_entry(root, index, path, execution)?
                .as_ref()
                == entry,
            "Git index did not accept the staged document"
        );
        Ok(())
    }

    fn write_stage_zero(
        &self,
        root: &Path,
        expected: &IndexIdentity,
        entry: Option<&IndexEntry>,
        execution: &impl Execution,
    ) -> Result<()> {
        let deleted = match expected.rename_from() {
            Some(source) => Some(self.path(source)?),
            None => entry.is_none().then(|| root.join(&expected.path)),
        };
        self.edit_index(&expected.index, deleted.as_slice(), |index| {
            let current = self.read_index_entry(root, index, &expected.path, execution)?;
            if let (Some(source), Some(_)) = (&deleted, expected.rename_from()) {
                ensure!(
                    current.is_none() && entry.is_some(),
                    "Git rename destination changed; refresh the comparison and select again"
                );
                let old = Self::index_relative_path(root, source)?;
                let baseline = self.read_index_entry(root, index, &old, execution)?;
                ensure!(
                    baseline.is_some() && baseline == expected.entry,
                    "Git rename source changed; refresh the comparison and select again"
                );
                self.update_stage_zero(root, index, &old, None, execution)?;
            } else {
                ensure!(
                    current == expected.entry,
                    "Git index changed; refresh the comparison and select again"
                );
            }
            self.update_stage_zero(root, index, &expected.path, entry, execution)
        })
    }

    fn prepare_document_stage(
        &self,
        document: &Path,
        contents: &str,
        expected: IndexIdentity,
        changes: &[LineChange],
        execution: &impl Execution,
    ) -> Result<DocumentStagePlan> {
        ensure!(!contents.contains('\0'), "Git document is binary");
        let canonical = self.file_system.canonicalize(document)?;
        let (root, index, path) = self.index_location(&canonical, execution)?;
        ensure!(
            index == expected.index && path == expected.path,
            "Git comparison belongs to a different document"
        );
        if let Some(original) = expected.rename_from() {
            let relative = canonical
                .strip_prefix(&self.root)?
                .to_str()
                .context("Git path is not UTF-8")?;
            let destination = zess_platform::slash_separated_path(relative);
            let (entries, _) = self.worktree_changes(SubmoduleStatus::IgnoreAll, execution)?;
            ensure!(
                entries.iter().any(|entry| {
                    entry.path == destination
                        && entry.original_path.as_deref() == Some(original)
                        && entry.status.is_rename(crate::DiffSide::Unstaged)
                }),
                "Git rename changed; refresh the comparison and select again"
            );
        } else {
            let current = self.read_index_entry(&root, &index, &path, execution)?;
            ensure!(
                current == expected.entry,
                "Git index changed; refresh the comparison and select again"
            );
        }

        let ComparisonContent::Text(original) =
            self.filtered_index_text(&root, &expected, execution)?
        else {
            bail!("Git index file is binary");
        };
        let staged = stage_changes(&original, contents, changes)?;
        let mode = self.stage_mode(&root, &expected, document, execution)?;
        Ok(DocumentStagePlan {
            root,
            expected,
            staged,
            mode,
        })
    }

    fn hash_worktree_text(
        &self,
        root: &Path,
        expected: &IndexIdentity,
        mode: String,
        text: &str,
        execution: &impl Execution,
    ) -> Result<IndexEntry> {
        let command = self.live_diff_command(
            root,
            &expected.index,
            &[
                "hash-object",
                "-w",
                &format!("--path={}", expected.path),
                "--stdin",
            ],
        );
        let output = execution.output_mutation(&command, text.as_bytes())?;
        ensure!(
            output.status.success(),
            "git hash-object: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        let oid = commit_oid(std::str::from_utf8(&output.stdout)?.trim_end_matches('\n'))?;
        Ok(IndexEntry {
            mode,
            oid: oid.into(),
        })
    }

    fn write_document_stage(
        &self,
        DocumentStagePlan {
            root,
            expected,
            staged,
            mode,
        }: DocumentStagePlan,
        execution: &impl Execution,
    ) -> Result<FilteredIndexEntry> {
        let entry = self.hash_worktree_text(&root, &expected, mode, &staged, execution)?;
        let index = IndexIdentity {
            index: expected.index.clone(),
            path: expected.path.clone(),
            rename_from: None,
            entry: Some(entry.clone()),
        };
        let ComparisonContent::Text(text) = self.filtered_index_text(&root, &index, execution)?
        else {
            bail!("Git index file is binary after filtering");
        };
        self.write_stage_zero(&root, &expected, Some(&entry), execution)?;
        Ok(FilteredIndexEntry { root, index, text })
    }

    pub fn stage_document_lines(
        &self,
        document: &Path,
        contents: &str,
        expected: IndexIdentity,
        changes: &[LineChange],
        execution: &impl Execution,
    ) -> Result<IndexSnapshot> {
        let written =
            self.write_document_index(document, contents, expected, changes, execution)?;
        Ok(written.snapshot(self, None, execution))
    }

    /// Stage the selected lines when the caller also reads a post-write status inventory.
    pub fn write_document_index(
        &self,
        document: &Path,
        contents: &str,
        expected: IndexIdentity,
        changes: &[LineChange],
        execution: &impl Execution,
    ) -> Result<FilteredIndexEntry> {
        let plan = self.prepare_document_stage(document, contents, expected, changes, execution)?;
        self.write_document_stage(plan, execution)
    }

    fn selected_deletion(
        &self,
        root: &Path,
        expected: &IndexIdentity,
        selection: &DeletionSelection,
        select: fn(&str, &str, &[LineChange]) -> Result<String>,
        execution: &impl Execution,
    ) -> Result<Option<IndexEntry>> {
        let DeletionSelection::Lines(changes) = selection else {
            return Ok(None);
        };
        let ComparisonContent::Text(text) = self.filtered_index_text(root, expected, execution)?
        else {
            bail!("Git index file is binary");
        };
        let selected = select(&text, "", changes)?;
        if selected.is_empty() || selected == text {
            return Ok(None);
        }
        let mode = expected
            .entry
            .as_ref()
            .context("Missing Git index entry")?
            .mode
            .clone();
        Ok(Some(self.hash_worktree_text(
            root, expected, mode, &selected, execution,
        )?))
    }

    pub fn restore_worktree_deletion(
        &self,
        document: &Path,
        expected: &IndexIdentity,
        selection: &DeletionSelection,
        execution: &impl Execution,
    ) -> Result<()> {
        self.ensure_worktree_file_deleted(document)?;
        let (root, index, path) = self.index_location(document, execution)?;
        ensure!(
            index == expected.index && path == expected.path && expected.entry.is_some(),
            "Git comparison belongs to a different document"
        );
        let _index_lock = self.lock_index(&index)?;
        ensure!(
            self.read_index_entry(&root, &index, &path, execution)? == expected.entry,
            "Git index changed; refresh the comparison and select again"
        );
        let temporary;
        let index = if let Some(entry) =
            self.selected_deletion(&root, expected, selection, restore_ranges, execution)?
        {
            temporary = tempfile::Builder::new()
                .prefix(INDEX_STAGING_PREFIX)
                .tempdir_in(index.parent().context("Git index has no parent")?)?;
            let private = temporary.path().join("index");
            self.update_stage_zero(&root, &private, &path, Some(&entry), execution)?;
            private
        } else {
            index
        };
        let command = self.live_diff_command(&root, &index, &["checkout-index", "--", &path]);
        let output = execution.output_mutation(&command, &[])?;
        ensure!(
            output.status.success(),
            "git checkout-index: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(())
    }
}
