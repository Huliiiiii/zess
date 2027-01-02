use super::selection::{ComparisonRows, DiffSelection, corresponding_row};
use super::*;
use zess_protocol::resource::ProjectChange;

pub(super) struct CombinedChanges {
    pub(super) staged: ComparisonRows,
    pub(super) unstaged: ComparisonRows,
    hunks: Vec<ProjectHunks>,
}

impl CombinedChanges {
    pub(super) fn new(
        visible: &[AlignedChange],
        staged: ComparisonRows,
        unstaged: ComparisonRows,
    ) -> Self {
        let hunks = visible
            .iter()
            .map(|item| DiffSelection::hunk_on_index(&item.lines, &staged, &unstaged))
            .collect();
        Self {
            staged,
            unstaged,
            hunks,
        }
    }

    pub(super) fn marker(&self, index: usize) -> HunkMarker {
        if self.hunks[index].can_stage() {
            HunkMarker::Unstaged
        } else {
            HunkMarker::Staged
        }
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
    fn rows(self) -> (SectionSource, usize) {
        match self {
            Self::IndexLine(row) => (SectionSource::Baseline, row),
            Self::WorktreeLine(row) => (SectionSource::Current, row),
        }
    }

    fn included_in(self, changes: &[LineChange]) -> bool {
        let (side, row) = self.rows();
        let next = changes.partition_point(|change| side.comparison_ranges(change).0.end <= row);
        changes
            .get(next)
            .is_some_and(|change| side.comparison_ranges(change).0.contains(&row))
    }

    fn after_stage(self, changes: &[LineChange]) -> Self {
        let Self::IndexLine(mut line) = self else {
            return self;
        };
        let next = changes.partition_point(|change| change.original.end <= line);
        for change in &changes[..next] {
            line = line - change.original.len() + change.modified.len();
        }
        Self::IndexLine(line)
    }
}

struct StageHunk<'a> {
    visible: &'a LineChange,
    unstaged: &'a [LineChange],
    staged: &'a [AlignedChange],
}

impl StageHunk<'_> {
    fn lines(&self) -> impl Iterator<Item = StageLine> {
        let current = self
            .unstaged
            .iter()
            .flat_map(|change| change.modified.clone())
            .map(StageLine::WorktreeLine);
        let baseline = self
            .unstaged
            .iter()
            .flat_map(|change| change.original.clone())
            .map(StageLine::IndexLine);
        current.chain(baseline)
    }

    fn position(&self, target: StageLine) -> Option<SourcePosition> {
        let (source, row) = target.rows();
        let line = match source {
            SectionSource::Current => row,
            SectionSource::Baseline => corresponding_row(self.staged, SectionSource::Current, row)?,
        };
        source
            .comparison_ranges(self.visible)
            .0
            .contains(&line)
            .then_some(SourcePosition::line(source, line))
    }

    fn first_line(&self) -> Option<StageLine> {
        self.lines()
            .find(|&line| self.position(line).is_some())
            .or_else(|| self.lines().next())
    }

    fn anchor(&self) -> SourcePosition {
        if self.visible.modified.is_empty() {
            SourcePosition::line(SectionSource::Baseline, self.visible.original.start)
        } else {
            SourcePosition::line(SectionSource::Current, self.visible.modified.start)
        }
    }
}

impl Editor {
    fn stage_hunk_at(&self, index: usize) -> Option<StageHunk<'_>> {
        let visible = &self.published.changes[index].lines;
        let (unstaged, staged) = match &self.published.combined {
            Some(projection) => (
                projection.hunks[index].unstaged.as_slice(),
                projection.staged.split.as_ref(),
            ),
            None if matches!(self.source, Source::Staged { .. }) => return None,
            None => (std::slice::from_ref(visible), &[][..]),
        };
        (!unstaged.is_empty()).then_some(StageHunk {
            visible,
            unstaged,
            staged,
        })
    }

    pub(crate) fn stage_target(
        &self,
        layout: Layout,
        cursor: (SectionSource, usize),
        hunks: &ProjectHunks,
    ) -> Option<StageTarget> {
        let (source, line) = cursor;
        let edge = self.source_row(layout, line, source == SectionSource::Baseline);
        self.project_hunks()
            .enumerate()
            .find_map(|(index, change)| {
                let (range, _) = source.comparison_ranges(change);
                if range.end <= line {
                    return None;
                }
                let hunk = self.stage_hunk_at(index)?;
                let within_hunk = range.contains(&line);
                let target = if within_hunk {
                    hunk.lines()
                        .filter(|target| !target.included_in(&hunks.unstaged))
                        .filter_map(|target| {
                            let point = hunk.position(target)?;
                            let row = self.source_row(
                                layout,
                                point.line,
                                point.source == SectionSource::Baseline,
                            );
                            (row > edge).then_some((row, target))
                        })
                        .min_by_key(|(row, _)| *row)?
                        .1
                } else {
                    hunk.first_line()?
                };
                Some(StageTarget {
                    line: target.after_stage(&hunks.unstaged),
                    within_hunk,
                })
            })
    }

    pub(crate) fn first_stage_target(&self, index: usize) -> Option<StageTarget> {
        Some(StageTarget {
            line: self.stage_hunk_at(index)?.first_line()?,
            within_hunk: false,
        })
    }

    pub(crate) fn resolve_stage_target(
        &self,
        target: StageTarget,
    ) -> Option<(SectionSource, usize)> {
        self.project_hunks().enumerate().find_map(|(index, _)| {
            let hunk = self.stage_hunk_at(index)?;
            if !target.line.included_in(hunk.unstaged) {
                return None;
            }
            let point = hunk.position(target.line).unwrap_or_else(|| hunk.anchor());
            Some((point.source, point.line))
        })
    }

    pub(crate) fn project_selection(
        &self,
        documents: &Documents,
        selection: Option<&SectionSelection>,
    ) -> Result<ProjectHunks> {
        ensure!(
            self.section_layout_ready(documents),
            "wait for the Git comparison to finish"
        );
        let lines = self.project_lines(documents, selection)?;
        if let Some(projection) = &self.published.combined {
            if lines.is_cursor() {
                let index = self.published.changes.iter().position(|change| {
                    lines.original.intersects(&change.lines.original)
                        || lines.modified.intersects(&change.lines.modified)
                });
                return Ok(index
                    .map(|index| projection.hunks[index].clone())
                    .unwrap_or_default());
            }
            return Ok(lines.project(&projection.staged, &projection.unstaged, None));
        }
        let changes = if lines.is_cursor() {
            lines
                .intersecting_hunks(self.project_hunks())
                .cloned()
                .collect()
        } else {
            let current = documents
                .text(self.pane.buffer_id)
                .context("document has not loaded")?;
            lines.changes(&self.published.comparison_rows(current).split)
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
        self.project_selection(documents, None)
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
