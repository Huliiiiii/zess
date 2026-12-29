use std::ops::RangeInclusive;

use zess_git::LineChange;
use zess_text::TextBuffer;

use super::{AlignedChange, Layout, SectionSource, project::SectionRow, section_diff::SectionDiff};
use crate::presentation::{ChangedLine, InlineChange};

/// Project patch blocks with the same pairing and inline highlights as a live comparison.
/// All input ranges are patch rows, including the gaps between hunks.
pub(in crate::pages) struct PatchProjection {
    diff: SectionDiff,
    split: Vec<SectionRow>,
    first_raw: usize,
    anchors: Vec<usize>,
}

impl PatchProjection {
    pub(in crate::pages) fn new(
        original: (&TextBuffer, &[usize]),
        current: (&TextBuffer, &[usize]),
        blocks: &[RangeInclusive<usize>],
    ) -> Self {
        let lines = |rows: &[usize], block: &RangeInclusive<usize>| {
            rows.partition_point(|row| row < block.start())
                ..rows.partition_point(|row| row <= block.end())
        };
        let changes = blocks
            .iter()
            .map(|block| LineChange {
                original: lines(original.1, block),
                modified: lines(current.1, block),
            })
            .collect();
        let hunks = AlignedChange::project(changes);
        let diff = SectionDiff::new(original.0, current.0, &hunks, false);
        let extra = diff
            .split
            .last()
            .map_or(0, |change| change.split.end - change.lines.modified.end);
        let split: Vec<_> = (0..current.1.len() + extra)
            .map(|row| SectionRow::project(&diff.split, &hunks, row, Layout::Split))
            .collect();
        let first_raw = original
            .1
            .first()
            .into_iter()
            .chain(current.1.first())
            .copied()
            .min()
            .unwrap_or(0);
        let end = original
            .1
            .last()
            .max(current.1.last())
            .map_or(0, |row| row + 1);
        let mut anchors = vec![0; end - first_raw];
        for (display, row) in split.iter().enumerate() {
            for (source, line) in [(original, row.original), (current, row.current)] {
                if let Some(line) = line {
                    anchors[source.1[line] - first_raw] = display;
                }
            }
        }
        Self {
            diff,
            split,
            first_raw,
            anchors,
        }
    }

    pub(in crate::pages) fn rows(&self) -> impl Iterator<Item = (Option<usize>, Option<usize>)> {
        self.split.iter().map(|row| (row.original, row.current))
    }

    pub(in crate::pages) fn gaps(
        &self,
        side: SectionSource,
        first: usize,
        height: usize,
    ) -> impl Iterator<Item = (usize, bool)> {
        self.split[first..first + height]
            .iter()
            .enumerate()
            .filter_map(move |(offset, row)| {
                let source = match side {
                    SectionSource::Baseline => row.original,
                    SectionSource::Current => row.current,
                };
                source.is_none().then_some((offset, row.interior_gap))
            })
    }

    pub(in crate::pages) fn inline(
        &self,
        raw: usize,
        line: usize,
        change: ChangedLine,
    ) -> InlineChange<'_> {
        let row = self.anchors[raw - self.first_raw];
        self.diff
            .inline_change(self.split[row].replacement_start, line, change)
    }
}
