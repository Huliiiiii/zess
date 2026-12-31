use std::ops::{Range, RangeInclusive};

use zess_git::{DiffSide, LineChange};

use super::{AlignedChange, PublishedDiff, SectionSource};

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

    fn contains(&self, line: usize) -> bool {
        match self {
            Self::Cursor(cursor) => *cursor == line,
            Self::Ranges(ranges) => ranges.iter().any(|range| range.contains(&line)),
        }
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
        for pair in self.intersecting_hunks(split.iter().map(|run| &run.lines)) {
            if self.original.covers(&pair.original) && self.modified.covers(&pair.modified) {
                push_range(&mut ranges, pair.original.clone(), pair.modified.clone());
                continue;
            }
            if pair.original.len() == pair.modified.len() {
                for (old, new) in pair.original.clone().zip(pair.modified.clone()) {
                    if self.original.contains(old) || self.modified.contains(new) {
                        push_range(&mut ranges, old..old + 1, new..new + 1);
                    }
                }
            } else {
                for old in pair
                    .original
                    .clone()
                    .filter(|&line| self.original.contains(line))
                {
                    push_range(
                        &mut ranges,
                        old..old + 1,
                        pair.modified.start..pair.modified.start,
                    );
                }
                for new in pair
                    .modified
                    .clone()
                    .filter(|&line| self.modified.contains(line))
                {
                    push_range(
                        &mut ranges,
                        pair.original.end..pair.original.end,
                        new..new + 1,
                    );
                }
            }
        }
        ranges
    }

    pub(super) fn on_index<'a>(
        self,
        visible: impl Iterator<Item = &'a LineChange>,
        staged: &PublishedDiff,
        unstaged: &PublishedDiff,
    ) -> ProjectHunks {
        let (lines, whole) = if self.is_cursor() {
            let Some(change) = self.intersecting_hunks(visible).next() else {
                return ProjectHunks::default();
            };
            if let Some(other) = unstaged.changes[touching(change, &unstaged.changes)].first()
                && other.lines.modified == change.modified
            {
                return ProjectHunks::for_side(vec![other.lines.clone()], DiffSide::Unstaged);
            }
            let lines = Self {
                original: SelectedLines::range(change.original.clone()),
                modified: SelectedLines::range(change.modified.clone()),
            };
            (lines, Some(change))
        } else {
            (self, None)
        };
        let original = map_selected_lines(&lines.original, staged, SectionSource::Baseline, whole);
        let modified = map_selected_lines(&lines.modified, unstaged, SectionSource::Current, whole);
        let stage = Self {
            original,
            modified: lines.modified,
        };
        let unstage = Self {
            original: lines.original,
            modified,
        };
        ProjectHunks {
            unstaged: stage.changes(unstaged.split_changes()),
            staged: unstage.changes(staged.split_changes()),
        }
    }
}

fn push_range(changes: &mut Vec<LineChange>, original: Range<usize>, modified: Range<usize>) {
    if let Some(last) = changes.last_mut()
        && last.original.end == original.start
        && last.modified.end == modified.start
    {
        last.original.end = original.end;
        last.modified.end = modified.end;
    } else {
        changes.push(LineChange { original, modified });
    }
}

fn map_selected_lines(
    lines: &SelectedLines,
    comparison: &PublishedDiff,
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
    let split = comparison.split_changes();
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

// Compare both changes in live document coordinates. A deletion occupies
// a boundary, so touching ranges count even if their intersection is empty.
pub(super) fn touching(change: &LineChange, unstaged: &[AlignedChange]) -> Range<usize> {
    let start = unstaged.partition_point(|other| other.lines.modified.end < change.modified.start);
    let end = unstaged.partition_point(|other| other.lines.modified.start <= change.modified.end);
    start..end
}

#[derive(Default)]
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
