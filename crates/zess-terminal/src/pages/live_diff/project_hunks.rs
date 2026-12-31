use super::selection::{DiffSelection, touching};
use super::*;
use zess_protocol::resource::ProjectChange;

pub(super) fn marker(change: &LineChange, unstaged: &[AlignedChange]) -> HunkMarker {
    if touching(change, unstaged).is_empty() {
        HunkMarker::Staged
    } else {
        HunkMarker::Unstaged
    }
}

impl ProjectHunks {
    pub(crate) fn deletion<'a>(
        &self,
        unstaged: &'a Editor,
    ) -> Result<(&'a str, &'a IndexIdentity, zess_git::DeletionSelection)> {
        ensure!(self.can_stage(), "select an unstaged deletion");
        let Source::WorktreeDeletion(index) = &unstaged.source else {
            anyhow::bail!("open a deletion comparison to stage a deleted file");
        };
        let selection = if self.unstaged.len() == 1
            && self.unstaged[0].original.start == 0
            && unstaged
                .published
                .index
                .line_to_char(self.unstaged[0].original.end)
                == unstaged.published.index.rope().len_chars()
        {
            zess_git::DeletionSelection::File
        } else {
            zess_git::DeletionSelection::Lines(self.unstaged.clone())
        };
        Ok((unstaged.worktree_path(), index, selection))
    }

    pub(crate) fn stage(&self, unstaged: &Editor, documents: &mut Documents) -> Result<()> {
        ensure!(self.can_stage(), "select an unstaged hunk");
        ensure!(
            unstaged.section_layout_ready(documents),
            "wait for the Git comparison to finish"
        );
        unstaged.stage_selected_changes(documents, self.unstaged.clone())
    }

    pub(crate) fn restore(&self, unstaged: &Editor, documents: &mut Documents) -> Result<()> {
        ensure!(self.can_stage(), "select an unstaged hunk");
        ensure!(
            matches!(unstaged.source, Source::Worktree(_))
                && unstaged.section_layout_ready(documents)
                && unstaged.baseline_confirmed(),
            "wait for the Git comparison to finish"
        );
        restore_worktree_changes(
            unstaged.pane,
            documents,
            &unstaged.published.index.text(),
            &self.unstaged,
        )
    }

    pub(crate) fn unstage(&self, staged: &Editor, documents: &Documents) -> Result<ProjectChange> {
        ensure!(self.can_unstage(), "select a staged hunk");
        ensure!(
            staged.pending_baseline.is_none() && documents.text(staged.pane.buffer_id).is_some(),
            "wait for the Git comparison to finish"
        );
        let Source::Staged {
            patch_revision,
            hunks,
        } = &staged.source
        else {
            anyhow::bail!("open a staged comparison to unstage a hunk");
        };
        let revision = patch_revision.context("No staged text hunks to unstage")?;
        let target = staged.target.clone();
        let mut rows = Vec::new();
        for change in &self.staged {
            let Some(covered) = covered_hunks(change, hunks) else {
                return Ok(ProjectChange::Unstage {
                    revision,
                    target,
                    ranges: self.staged.clone(),
                });
            };
            rows.extend(covered.iter().map(|hunk| hunk.rows.clone()));
        }
        ensure!(!rows.is_empty(), "select a staged hunk");
        Ok(ProjectChange::Patch(PagePatch {
            revision,
            side: DiffSide::Staged,
            target,
            rows,
        }))
    }
}

// A projected edit can include unchanged context on either side. The Git
// patch is equivalent only when the boundaries lie in corresponding gaps.
fn covered_hunks<'a>(range: &LineChange, hunks: &'a [StagedHunk]) -> Option<&'a [StagedHunk]> {
    let start = hunks.partition_point(|hunk| {
        hunk.change.original.end <= range.original.start
            && hunk.change.modified.end <= range.modified.start
    });
    let end = hunks.partition_point(|hunk| {
        hunk.change.original.start < range.original.end
            || hunk.change.modified.start < range.modified.end
    });
    let covered = &hunks[start..end];
    let first = &covered.first()?.change;
    let last = &covered.last()?.change;
    if first.original.start.checked_sub(range.original.start)?
        != first.modified.start.checked_sub(range.modified.start)?
        || range.original.end.checked_sub(last.original.end)?
            != range.modified.end.checked_sub(last.modified.end)?
    {
        return None;
    }
    Some(covered)
}

impl Editor {
    pub(crate) fn can_stage_hunk(&self, change: &LineChange) -> bool {
        if let Some(unstaged) = &self.published.unstaged_changes {
            !touching(change, unstaged).is_empty()
        } else {
            !matches!(self.source, Source::Staged { .. })
        }
    }

    pub(crate) fn project_selection(
        &self,
        documents: &Documents,
        selection: Option<&SectionSelection>,
        combined: Option<(&Editor, &Editor)>,
    ) -> Result<ProjectHunks> {
        ensure!(
            self.section_layout_ready(documents),
            "wait for the Git comparison to finish"
        );
        let lines = self.project_lines(documents, selection)?;
        if let Some((staged, unstaged)) = combined {
            ensure!(
                staged.section_layout_ready(documents)
                    && unstaged.section_layout_ready(documents)
                    && documents
                        .text(staged.pane.buffer_id)
                        .is_some_and(|snapshot| snapshot.rope() == unstaged.published.index.rope()),
                "wait for the Git comparison to finish"
            );
            return Ok(lines.on_index(
                self.project_hunks(),
                &staged.published,
                &unstaged.published,
            ));
        }
        ensure!(
            self.published.unstaged_changes.is_none(),
            "wait for the Git comparison to finish"
        );
        let changes = if lines.is_cursor() {
            lines
                .intersecting_hunks(self.project_hunks())
                .cloned()
                .collect()
        } else if self.published.section_diff.is_some()
            || !self
                .published
                .changes
                .iter()
                .any(|change| section_diff::is_replacement(&change.lines))
        {
            lines.changes(self.published.split_changes())
        } else {
            let current = documents
                .text(self.pane.buffer_id)
                .context("document has not loaded")?;
            let split = section_diff::SectionDiff::split_changes(
                &self.published.index,
                current,
                &self.published.changes,
            );
            lines.changes(&split)
        };
        Ok(ProjectHunks::for_side(changes, self.target().0))
    }

    pub(crate) fn selected_changes(&self, documents: &Documents) -> Result<ProjectHunks> {
        if matches!(self.source, Source::Staged { .. }) && !self.in_select_mode(documents) {
            let (source, line) = self.cursor_source_line(documents)?;
            let (_, hunk) = self
                .staged_hunk_at(source, line, documents)
                .map_err(anyhow::Error::msg)?;
            return Ok(ProjectHunks::for_side(
                vec![hunk.change.clone()],
                DiffSide::Staged,
            ));
        }
        self.project_selection(documents, None, None)
    }

    fn project_lines(
        &self,
        documents: &Documents,
        selection: Option<&SectionSelection>,
    ) -> Result<DiffSelection> {
        let current = documents
            .text(self.pane.buffer_id)
            .context("document has not loaded")?;
        let Some(selection) = selection else {
            return Ok(if self.focus.is_baseline() {
                DiffSelection {
                    original: selected_source_lines(&self.published.index, BASELINE_VIEW),
                    modified: SelectedLines::Ranges(Vec::new()),
                }
            } else {
                DiffSelection {
                    original: SelectedLines::Ranges(Vec::new()),
                    modified: selected_source_lines(current, self.pane.view_id),
                }
            });
        };

        let mut original_lines = Vec::new();
        let mut current_lines = Vec::new();
        let mut select = |source, range: &Range<usize>| {
            if range.is_empty() {
                return;
            }
            let (text, lines) = match source {
                SectionSource::Baseline => (&self.published.index, &mut original_lines),
                SectionSource::Current => (current, &mut current_lines),
            };
            lines.extend(
                self.visible_characters(text, source, range.clone())
                    .map(|visible| {
                        text.rope().char_to_line(visible.start)
                            ..=text.rope().char_to_line(visible.end - 1)
                    }),
            );
        };
        match selection {
            SectionSelection::Source { source, range } => select(*source, range),
            SectionSelection::Unified {
                layout,
                original,
                current,
            } => {
                if let Some(range) = original {
                    for (_, deletion) in self.unified_deletions(documents, *layout, range.clone()) {
                        select(SectionSource::Baseline, &deletion);
                    }
                }
                if let Some(range) = current {
                    select(SectionSource::Current, range);
                }
            }
        }
        Ok(DiffSelection {
            original: SelectedLines::Ranges(original_lines),
            modified: SelectedLines::Ranges(current_lines),
        })
    }
}
