use super::selection::{DiffSelection, corresponding_row, touching};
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
            ..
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct StageTarget {
    line: StageLine,
    pub(crate) within_hunk: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StageLine {
    WorktreeLine(usize),
    IndexLine(usize),
}

impl StageLine {
    fn after_stage(self, changes: &[LineChange]) -> Option<Self> {
        match self {
            Self::WorktreeLine(line) => {
                let next = changes.partition_point(|change| change.modified.end <= line);
                changes
                    .get(next)
                    .is_none_or(|change| line < change.modified.start)
                    .then_some(self)
            }
            Self::IndexLine(mut line) => {
                let next = changes.partition_point(|change| change.original.end <= line);
                if changes
                    .get(next)
                    .is_some_and(|change| change.original.contains(&line))
                {
                    return None;
                }
                for change in &changes[..next] {
                    line = line - change.original.len() + change.modified.len();
                }
                Some(Self::IndexLine(line))
            }
        }
    }
}

impl Editor {
    fn stage_rows<'a>(
        &'a self,
        change: &'a LineChange,
        combined: Option<(&'a Editor, &'a Editor)>,
    ) -> impl Iterator<Item = (StageLine, SourcePosition)> + 'a {
        let changes = match combined {
            Some((_, unstaged)) => unstaged.published.split_changes(),
            None if self.published.unstaged_changes.is_some()
                || matches!(self.source, Source::Staged { .. }) =>
            {
                &[]
            }
            None => self.published.split_changes(),
        };
        let current = changes[touching(change, changes)].iter().flat_map(|item| {
            let rows = &item.lines.modified;
            let first = rows.start.max(change.modified.start);
            let end = rows.end.min(change.modified.end);
            (first..end).map(|line| {
                let source = SectionSource::Current;
                (
                    StageLine::WorktreeLine(line),
                    SourcePosition::line(source, line),
                )
            })
        });
        let baseline = change.original.clone().filter_map(move |row| {
            let source = SectionSource::Baseline;
            let index = if let Some((staged, _)) = combined {
                corresponding_row(staged.published.split_changes(), source, row)?
            } else {
                row
            };
            let position = changes.partition_point(|item| item.lines.original.end <= index);
            changes
                .get(position)?
                .lines
                .original
                .contains(&index)
                .then_some((
                    StageLine::IndexLine(index),
                    SourcePosition::line(source, row),
                ))
        });
        current.chain(baseline)
    }

    pub(crate) fn stage_target(
        &self,
        layout: Layout,
        cursor: (SectionSource, usize),
        hunks: &ProjectHunks,
        combined: Option<(&Editor, &Editor)>,
    ) -> Option<StageTarget> {
        let (source, line) = cursor;
        let edge = self.source_row(layout, line, source == SectionSource::Baseline);
        self.project_hunks().find_map(|change| {
            let (range, _) = source.comparison_ranges(change);
            if range.end <= line {
                return None;
            }
            if range.start > line {
                let (line, _) = self.stage_rows(change, combined).next()?;
                return Some(StageTarget {
                    line: line.after_stage(&hunks.unstaged)?,
                    within_hunk: false,
                });
            }
            self.stage_rows(change, combined)
                .filter_map(|(target, point)| {
                    let row = self.source_row(
                        layout,
                        point.line,
                        point.source == SectionSource::Baseline,
                    );
                    if row <= edge {
                        return None;
                    }
                    Some((row, target.after_stage(&hunks.unstaged)?))
                })
                .min_by_key(|(row, _)| *row)
                .map(|(_, line)| StageTarget {
                    line,
                    within_hunk: true,
                })
        })
    }

    pub(crate) fn first_stage_target(
        &self,
        change: &LineChange,
        combined: Option<(&Editor, &Editor)>,
    ) -> Option<StageTarget> {
        self.stage_rows(change, combined)
            .next()
            .map(|(line, _)| StageTarget {
                line,
                within_hunk: false,
            })
    }

    pub(crate) fn resolve_stage_target(
        &self,
        target: StageTarget,
        combined: Option<(&Editor, &Editor)>,
    ) -> Option<(SectionSource, usize)> {
        let (source, line) = match target.line {
            StageLine::WorktreeLine(line) => (SectionSource::Current, line),
            StageLine::IndexLine(index) => {
                let line = if let Some((staged, _)) = combined {
                    corresponding_row(
                        staged.published.split_changes(),
                        SectionSource::Current,
                        index,
                    )?
                } else {
                    index
                };
                (SectionSource::Baseline, line)
            }
        };
        self.project_hunks()
            .filter(|change| source.comparison_ranges(change).0.contains(&line))
            .flat_map(|change| self.stage_rows(change, combined))
            .find(|(candidate, _)| *candidate == target.line)
            .map(|(_, point)| (point.source, point.line))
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
                    && staged.shares_index(unstaged),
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
