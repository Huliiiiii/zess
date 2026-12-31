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
        selection: DeletionSelection,
    },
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
                        selection,
                    } => {
                        let document = self.path(path)?;
                        self.ensure_worktree_file_deleted(&document)?;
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
                        let entry = self.selected_deletion(
                            &root,
                            expected,
                            selection,
                            stage_changes,
                            execution,
                        )?;
                        self.update_stage_zero(&root, index, &path, entry.as_ref(), execution)?;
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
        let (root, _, path) = self.index_location(&self.path(&target.path)?, execution)?;
        let header = raw.lines().take_while(|line| !line.starts_with("@@ "));

        let text = restore_ranges(&original, &staged, ranges)?;
        if text.is_empty()
            && header
                .clone()
                .any(|line| line.starts_with("new file mode "))
        {
            return self.update_stage_zero(&root, index, &path, None, execution);
        }
        let mode = if let Some(entry) = self.read_index_entry(&root, index, &path, execution)? {
            entry.mode
        } else {
            header
                .filter_map(|line| line.strip_prefix("deleted file mode "))
                .find(|mode| matches!(*mode, "100644" | "100755"))
                .context("missing Git file mode")?
                .to_owned()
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
