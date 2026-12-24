use super::*;
use crate::{DiffTarget, PatchRequest, StagedDiff};

pub enum ProjectEdit {
    Patch(PatchRequest),
    Unstage {
        target: DiffTarget,
        raw: String,
        ranges: Vec<LineChange>,
    },
    StageDeletion {
        path: String,
        index: IndexIdentity,
    },
}

fn restore_ranges(head: &str, staged: &str, ranges: &[LineChange]) -> Result<String> {
    let original = head.split_inclusive('\n').collect::<Vec<_>>();
    let modified = staged.split_inclusive('\n').collect::<Vec<_>>();
    let mut result = String::new();
    let mut head_end = 0;
    let mut index_end = 0;
    for range in ranges {
        ensure!(
            head_end <= range.original.start
                && range.original.start <= range.original.end
                && range.original.end <= original.len()
                && index_end <= range.modified.start
                && range.modified.start <= range.modified.end
                && range.modified.end <= modified.len(),
            "invalid project diff line ranges"
        );
        result.extend(modified[index_end..range.modified.start].iter().copied());
        result.extend(original[range.original.clone()].iter().copied());
        head_end = range.original.end;
        index_end = range.modified.end;
    }
    result.extend(modified[index_end..].iter().copied());
    ensure!(result != staged, "No Git changes selected");
    Ok(result)
}

impl Repository {
    pub fn apply_project_changes(
        &self,
        edits: &[ProjectEdit],
        execution: &impl Execution,
    ) -> Result<()> {
        ensure!(!edits.is_empty(), "No Git changes selected");
        let public = self.index_path(execution)?;
        let deleted = edits
            .iter()
            .filter_map(|edit| match edit {
                ProjectEdit::StageDeletion { path, .. } => Some(self.path(path)),
                _ => None,
            })
            .collect::<Result<Vec<_>>>()?;

        self.edit_index(&public, &deleted, |index| {
            for edit in edits {
                match edit {
                    ProjectEdit::Patch(request) => {
                        self.apply_patch_to_index(request, index, execution)?;
                    }
                    ProjectEdit::Unstage {
                        target,
                        raw,
                        ranges,
                    } => {
                        self.unstage_ranges(index, target, raw, ranges, execution)?;
                    }
                    ProjectEdit::StageDeletion {
                        path,
                        index: expected,
                    } => {
                        let document = self.path(path)?;
                        let (root, current, path) = self.index_location(&document, execution)?;
                        ensure!(
                            current == expected.index
                                && current == public
                                && path == expected.path
                                && expected.entry.is_some()
                                && self.read_index_entry(&root, index, &path, execution)?
                                    == expected.entry,
                            "Git index changed; refresh the comparison and select again"
                        );
                        self.update_stage_zero(&root, index, &path, None, execution)?;
                    }
                }
            }
            Ok(())
        })
    }

    fn unstage_ranges(
        &self,
        index: &Path,
        target: &DiffTarget,
        raw: &str,
        ranges: &[LineChange],
        execution: &impl Execution,
    ) -> Result<()> {
        let ComparisonContent::Text(StagedDiff {
            original,
            staged,
            patch,
            ..
        }) = self.staged_diff(target, execution)?
        else {
            bail!("Git comparison is binary");
        };
        ensure!(
            patch.as_deref() == Some(raw),
            "Git diff changed; refreshed preview, select the changes again"
        );
        ensure!(!ranges.is_empty(), "No Git changes selected");
        let (root, _, path) = self.index_location(&self.path(&target.path)?, execution)?;
        let header = raw.lines().take_while(|line| !line.starts_with("@@ "));

        // A primary hunk can span just one line of a recreated file. If either
        // blob is absent, undo the file creation or deletion as a whole.
        if header
            .clone()
            .any(|line| line.starts_with("new file mode "))
        {
            return self.update_stage_zero(&root, index, &path, None, execution);
        }
        let (mode, text) =
            if let Some(entry) = self.read_index_entry(&root, index, &path, execution)? {
                (entry.mode, restore_ranges(&original, &staged, ranges)?)
            } else {
                let mode = header
                    .filter_map(|line| line.strip_prefix("deleted file mode "))
                    .find(|mode| matches!(*mode, "100644" | "100755"))
                    .context("missing Git file mode")?;
                (mode.to_owned(), original)
            };

        // Both inputs are repository blobs. Running clean filters here would transform them twice.
        let command = self.live_diff_command(&root, index, &["hash-object", "-w", "--stdin"]);
        let output = execution.output_mutation(&command, text.as_bytes())?;
        ensure!(
            output.status.success(),
            "git hash-object: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        let oid = commit_oid(std::str::from_utf8(&output.stdout)?.trim_end_matches('\n'))?;
        let entry = IndexEntry {
            mode,
            oid: oid.into(),
        };
        self.update_stage_zero(&root, index, &path, Some(&entry), execution)
    }
}
