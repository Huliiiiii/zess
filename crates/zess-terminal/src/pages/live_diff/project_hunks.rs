use super::*;
use zess_protocol::resource::ProjectChange;

// Compare both changes in live document coordinates. A deletion occupies
// a boundary, so touching ranges count even if their intersection is empty.
fn touching(change: &LineChange, unstaged: &[AlignedChange]) -> Range<usize> {
    let start = unstaged.partition_point(|other| other.lines.modified.end < change.modified.start);
    let end = unstaged.partition_point(|other| other.lines.modified.start <= change.modified.end);
    start..end
}

fn exact(change: &LineChange, auxiliary: &[AlignedChange]) -> bool {
    auxiliary
        .first()
        .is_some_and(|first| first.lines.modified == change.modified)
}

pub(super) fn marker(change: &LineChange, unstaged: &[AlignedChange]) -> HunkMarker {
    if touching(change, unstaged).is_empty() {
        HunkMarker::Staged
    } else {
        HunkMarker::Unstaged
    }
}

#[derive(Default)]
pub(crate) struct ProjectHunks {
    stage: Vec<LineChange>,
    unstage: Vec<LineChange>,
}

impl ProjectHunks {
    fn selected<'a>(
        changes: impl Iterator<Item = &'a LineChange>,
        unstaged: &[AlignedChange],
    ) -> Self {
        let mut selected = Self::default();
        let mut staged_until = 0;
        let mut previous_end = None;
        for change in changes {
            let overlap = touching(change, unstaged);
            let first = overlap.start.max(staged_until);
            selected.stage.extend(
                unstaged[first..overlap.end]
                    .iter()
                    .map(|other| other.lines.clone()),
            );
            staged_until = overlap.end;

            let auxiliary = &unstaged[overlap.clone()];
            if exact(change, auxiliary) {
                continue;
            }

            // In a gap the Index and document have identical lines, but the
            // preceding unstaged hunk may have changed the line count.
            let (index, live) = unstaged[..overlap.start].last().map_or((0, 0), |previous| {
                (previous.lines.original.end, previous.lines.modified.end)
            });
            let mut start = index + (change.modified.start - live);
            let mut end = index + (change.modified.end - live);
            let mut live_end = change.modified.end;
            if let (Some(first), Some(last)) = (auxiliary.first(), auxiliary.last()) {
                start = start.min(first.lines.original.start);
                live_end = live_end.max(last.lines.modified.end);
                end = last.lines.original.end + (live_end - last.lines.modified.end);
            }

            // Shared unstaged changes join the selected hunks into one Index edit.
            if previous_end.is_some_and(|previous| change.modified.start <= previous)
                && let Some(previous) = selected.unstage.last_mut()
            {
                previous.original.end = change.original.end;
                previous.modified.end = end;
            } else {
                selected.unstage.push(LineChange {
                    original: change.original.clone(),
                    modified: start..end,
                });
            }
            previous_end = Some(live_end);
        }
        selected
    }

    pub(crate) const fn can_stage(&self) -> bool {
        !self.stage.is_empty()
    }

    pub(crate) const fn can_unstage(&self) -> bool {
        !self.unstage.is_empty()
    }

    pub(crate) const fn is_empty(&self) -> bool {
        !self.can_stage() && !self.can_unstage()
    }

    pub(crate) fn deletion<'a>(
        &self,
        unstaged: &'a Editor,
    ) -> Result<(&'a str, &'a IndexIdentity)> {
        ensure!(self.can_stage(), "select an unstaged deletion");
        let Source::WorktreeDeletion(index) = &unstaged.source else {
            anyhow::bail!("open a deletion comparison to stage a deleted file");
        };
        Ok((unstaged.worktree_path(), index))
    }

    pub(crate) fn stage(&self, unstaged: &Editor, documents: &mut Documents) -> Result<()> {
        ensure!(self.can_stage(), "select an unstaged hunk");
        ensure!(
            unstaged.section_layout_ready(documents),
            "wait for the Git comparison to finish"
        );
        let last = documents
            .line_count(unstaged.pane.buffer_id)
            .context("document has not loaded")?
            .saturating_sub(1);
        let lines = self
            .stage
            .iter()
            .map(|change| {
                let rows = change.modified_rows(last);
                rows.start..=rows.end - 1
            })
            .collect();
        unstaged.stage_selected_worktree_lines(documents, lines)
    }

    pub(crate) fn restore(&self, unstaged: &Editor, documents: &mut Documents) -> Result<()> {
        ensure!(self.can_stage(), "select an unstaged hunk");
        ensure!(
            matches!(unstaged.source, Source::Worktree(_))
                && unstaged.section_layout_ready(documents)
                && unstaged.baseline_confirmed(),
            "wait for the Git comparison to finish"
        );
        for change in self.stage.iter().rev() {
            unstaged.restore_change(change, documents)?;
        }
        Ok(())
    }

    pub(crate) fn unstage(&self, staged: &Editor, documents: &Documents) -> Result<ProjectChange> {
        ensure!(self.can_unstage(), "select a staged hunk");
        ensure!(
            staged.section_layout_ready(documents),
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
        for change in &self.unstage {
            let Some(covered) = covered_hunks(change, hunks) else {
                return Ok(ProjectChange::Unstage {
                    revision,
                    target,
                    ranges: self.unstage.clone(),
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
    ) -> Result<ProjectHunks> {
        ensure!(
            self.section_layout_ready(documents),
            "wait for the Git comparison to finish"
        );
        let current = documents
            .text(self.pane.buffer_id)
            .context("document has not loaded")?;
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
            Some(SectionSelection::Source { source, range }) => select(*source, range),
            Some(SectionSelection::Unified {
                layout,
                original,
                current,
            }) => {
                if let Some(range) = original {
                    for (_, deletion) in self.unified_deletions(documents, *layout, range.clone()) {
                        select(SectionSource::Baseline, &deletion);
                    }
                }
                if let Some(range) = current {
                    select(SectionSource::Current, range);
                }
            }
            None => {
                if self.focus.is_baseline() {
                    original_lines = selected_source_lines(&self.published.index, BASELINE_VIEW);
                } else {
                    current_lines = selected_source_lines(current, self.pane.view_id);
                }
            }
        }

        let selected = self.project_hunks().filter(|change| {
            (!change.original.is_empty() && intersects_selection(&change.original, &original_lines))
                || (!change.modified.is_empty()
                    && intersects_selection(&change.modified, &current_lines))
        });
        if let Some(unstaged) = &self.published.unstaged_changes {
            Ok(ProjectHunks::selected(selected, unstaged))
        } else if matches!(self.source, Source::Staged { .. }) {
            Ok(ProjectHunks {
                stage: Vec::new(),
                unstage: selected.cloned().collect(),
            })
        } else {
            Ok(ProjectHunks {
                stage: selected.cloned().collect(),
                unstage: Vec::new(),
            })
        }
    }
}
