use std::{
    ops::{Range, RangeInclusive},
    rc::Rc,
};

use zess_git::{DiffSide, LineChange};

use super::{AlignedChange, PublishedDiff, SectionSource, section_diff};
use zess_text::TextBuffer;

pub(super) enum SelectedLines {
    Cursor(usize),
    Ranges(Vec<RangeInclusive<usize>>),
}

impl SelectedLines {
    fn selected_rows(&self) -> impl Iterator<Item = usize> + '_ {
        let ranges: &[_] = match self {
            Self::Ranges(ranges) => ranges,
            Self::Cursor(_) => &[],
        };
        ranges.iter().cloned().flatten()
    }

    fn range(rows: Range<usize>) -> Self {
        Self::Ranges(if rows.is_empty() {
            Vec::new()
        } else {
            std::iter::once(rows.start..=rows.end - 1).collect()
        })
    }

    pub(super) fn intersects(&self, rows: &Range<usize>) -> bool {
        match self {
            Self::Cursor(line) => rows.contains(line),
            Self::Ranges(lines) => {
                !rows.is_empty()
                    && lines
                        .iter()
                        .any(|line| *line.start() < rows.end && rows.start <= *line.end())
            }
        }
    }

    fn covers(&self, rows: &Range<usize>) -> bool {
        match self {
            Self::Cursor(line) => rows.is_empty() || (rows.start == *line && rows.len() == 1),
            Self::Ranges(lines) => {
                let mut next = rows.start;
                for range in lines {
                    if *range.start() > next {
                        break;
                    }
                    next = next.max(*range.end() + 1);
                    if next >= rows.end {
                        return true;
                    }
                }
                rows.is_empty()
            }
        }
    }

    fn clips(&self, split: &[AlignedChange], side: SectionSource, out: &mut Vec<LineChange>) {
        let mut clip = |start: usize, end: usize| {
            let first =
                split.partition_point(|run| side.comparison_ranges(&run.lines).0.end <= start);
            for run in &split[first..] {
                let (from, to) = side.comparison_ranges(&run.lines);
                if from.start >= end {
                    break;
                }
                let selected = start.max(from.start)..end.min(from.end);
                if selected.is_empty() {
                    continue;
                }
                let other = if from.len() == to.len() {
                    to.start + (selected.start - from.start)..to.start + (selected.end - from.start)
                } else {
                    let anchor = match side {
                        SectionSource::Baseline => to.start,
                        SectionSource::Current => to.end,
                    };
                    anchor..anchor
                };
                let (original, modified) = match side {
                    SectionSource::Baseline => (selected, other),
                    SectionSource::Current => (other, selected),
                };
                out.push(LineChange { original, modified });
            }
        };
        match self {
            Self::Cursor(line) => clip(*line, *line + 1),
            Self::Ranges(lines) => {
                for range in lines {
                    clip(*range.start(), *range.end() + 1);
                }
            }
        }
    }
}

pub(super) struct ComparisonRows {
    pub(super) changes: Rc<[AlignedChange]>,
    pub(super) split: Rc<[AlignedChange]>,
}

impl ComparisonRows {
    pub(super) fn new(
        changes: Rc<[AlignedChange]>,
        original: &TextBuffer,
        current: &TextBuffer,
    ) -> Self {
        let split = if changes
            .iter()
            .any(|change| section_diff::is_replacement(&change.lines))
        {
            section_diff::SectionDiff::split_changes(original, current, &changes).into()
        } else {
            changes.clone()
        };
        Self { changes, split }
    }
}

impl PublishedDiff {
    pub(super) fn comparison_rows(&self, current: &TextBuffer) -> ComparisonRows {
        if let Some(diff) = &self.section_diff {
            return ComparisonRows {
                changes: self.changes.clone(),
                split: diff.split.clone(),
            };
        }
        ComparisonRows::new(self.changes.clone(), &self.index, current)
    }
}

pub(super) struct DiffSelection {
    pub(super) original: SelectedLines,
    pub(super) modified: SelectedLines,
}

impl DiffSelection {
    pub(super) const fn is_cursor(&self) -> bool {
        matches!(self.original, SelectedLines::Cursor(_))
            || matches!(self.modified, SelectedLines::Cursor(_))
    }

    pub(super) const fn current(lines: SelectedLines) -> Self {
        Self {
            original: SelectedLines::Ranges(Vec::new()),
            modified: lines,
        }
    }

    pub(super) fn intersecting_hunks<'a>(
        &self,
        changes: impl Iterator<Item = &'a LineChange>,
    ) -> impl Iterator<Item = &'a LineChange> {
        changes.filter(|change| {
            self.original.intersects(&change.original) || self.modified.intersects(&change.modified)
        })
    }

    pub(super) fn changes(&self, split: &[AlignedChange]) -> Vec<LineChange> {
        let mut ranges = Vec::new();
        self.original
            .clips(split, SectionSource::Baseline, &mut ranges);
        self.modified
            .clips(split, SectionSource::Current, &mut ranges);
        ranges.sort_unstable_by_key(|range| (range.original.start, range.modified.start));
        ranges.dedup_by(|next, last| {
            if last.original.end < next.original.start || last.modified.end < next.modified.start {
                return false;
            }
            last.original.end = last.original.end.max(next.original.end);
            last.modified.end = last.modified.end.max(next.modified.end);
            true
        });
        ranges
    }

    pub(super) fn hunk_on_index(
        change: &LineChange,
        staged: &ComparisonRows,
        unstaged: &ComparisonRows,
    ) -> ProjectHunks {
        if let Some(other) = unstaged.changes.get(
            unstaged
                .changes
                .partition_point(|run| run.lines.modified.start < change.modified.start),
        ) && other.lines.modified == change.modified
        {
            return ProjectHunks::for_side(vec![other.lines.clone()], DiffSide::Unstaged);
        }
        Self {
            original: SelectedLines::range(change.original.clone()),
            modified: SelectedLines::range(change.modified.clone()),
        }
        .project(staged, unstaged, Some(change))
    }

    pub(super) fn project(
        self,
        staged: &ComparisonRows,
        unstaged: &ComparisonRows,
        whole: Option<&LineChange>,
    ) -> ProjectHunks {
        let original = map_selected_lines(&self.original, staged, SectionSource::Baseline, whole);
        let modified = map_selected_lines(&self.modified, unstaged, SectionSource::Current, whole);
        let stage = Self {
            original,
            modified: self.modified,
        };
        let unstage = Self {
            original: self.original,
            modified,
        };
        ProjectHunks {
            unstaged: stage.changes(&unstaged.split),
            staged: unstage.changes(&staged.split),
        }
    }
}

fn map_selected_lines(
    lines: &SelectedLines,
    comparison: &ComparisonRows,
    side: SectionSource,
    whole: Option<&LineChange>,
) -> SelectedLines {
    let changes = &comparison.changes;
    if let Some(change) = whole {
        let source = side.comparison_ranges(change).0;
        if source.is_empty() {
            let anchor = changes
                .partition_point(|item| side.comparison_ranges(&item.lines).0.start < source.start);
            return changes
                .get(anchor)
                .map(|item| side.comparison_ranges(&item.lines))
                .filter(|(from, _)| *from == source)
                .map_or_else(
                    || SelectedLines::Ranges(Vec::new()),
                    |(_, target)| SelectedLines::range(target.clone()),
                );
        }
    }
    let mut mapped: Vec<RangeInclusive<usize>> = Vec::new();
    let split = &comparison.split;
    for row in lines.selected_rows() {
        if whole.is_some() {
            let position =
                changes.partition_point(|item| side.comparison_ranges(&item.lines).0.end <= row);
            if let Some((source, destination)) = changes
                .get(position)
                .map(|item| side.comparison_ranges(&item.lines))
                && !destination.is_empty()
                && source.contains(&row)
                && lines.covers(source)
            {
                if row == source.start {
                    mapped.push(destination.start..=destination.end - 1);
                }
                continue;
            }
        }
        let Some(dest) = corresponding_row(split, side, row) else {
            continue;
        };
        if let Some(last) = mapped.last_mut()
            && *last.end() + 1 == dest
        {
            *last = *last.start()..=dest;
        } else {
            mapped.push(dest..=dest);
        }
    }
    SelectedLines::Ranges(mapped)
}

pub(super) fn corresponding_row(
    split: &[AlignedChange],
    side: SectionSource,
    row: usize,
) -> Option<usize> {
    let position = split.partition_point(|item| side.comparison_ranges(&item.lines).0.end <= row);
    if let Some((source, target)) = split
        .get(position)
        .map(|item| side.comparison_ranges(&item.lines))
        && source.contains(&row)
    {
        return (source.len() == target.len()).then(|| target.start + (row - source.start));
    }
    if let Some(previous) = split[..position].last() {
        let (source, target) = side.comparison_ranges(&previous.lines);
        Some(target.end + (row - source.end))
    } else {
        Some(row)
    }
}

#[derive(Clone, Default)]
pub(crate) struct ProjectHunks {
    /// Index to live document changes for stage and restore.
    pub(super) unstaged: Vec<LineChange>,
    /// HEAD to Index ranges for unstage.
    pub(super) staged: Vec<LineChange>,
}

impl ProjectHunks {
    pub(super) fn for_side(changes: Vec<LineChange>, side: DiffSide) -> Self {
        let mut selected = Self::default();
        let target = match side {
            DiffSide::Staged => &mut selected.staged,
            DiffSide::Unstaged => &mut selected.unstaged,
        };
        *target = changes;
        selected
    }

    pub(crate) const fn can_stage(&self) -> bool {
        !self.unstaged.is_empty()
    }

    pub(crate) const fn can_unstage(&self) -> bool {
        !self.staged.is_empty()
    }

    pub(crate) const fn is_empty(&self) -> bool {
        !self.can_stage() && !self.can_unstage()
    }
}
