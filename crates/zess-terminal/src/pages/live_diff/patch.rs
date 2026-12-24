use std::ops::RangeInclusive;

use zess_git::LineChange;
use zess_text::TextBuffer;

use super::{AlignedChange, Layout, project::SectionRow, section_diff::SectionDiff};
use crate::presentation::{ChangedLine, InlineChange};

/// Project patch blocks with the same pairing and inline highlights as a live comparison.
/// All input ranges are patch rows, including the gaps between hunks.
pub(in crate::pages) struct PatchProjection {
    diff: SectionDiff,
    split: Vec<SectionRow>,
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
        let diff = SectionDiff::new(
            original.0,
            current.0,
            &AlignedChange::project(changes),
            false,
        );
        let extra = diff
            .split
            .last()
            .map_or(0, |change| change.split.end - change.lines.modified.end);
        let split: Vec<_> = (0..current.1.len() + extra)
            .map(|row| SectionRow::at(&diff.split, row, Layout::Split))
            .collect();
        let end = original
            .1
            .last()
            .max(current.1.last())
            .map_or(0, |row| row + 1);
        let mut anchors = vec![0; end];
        for (display, row) in split.iter().enumerate() {
            for (source, line) in [(original, row.original), (current, row.current)] {
                if let Some(line) = line {
                    anchors[source.1[line]] = display;
                }
            }
        }
        Self {
            diff,
            split,
            anchors,
        }
    }

    pub(in crate::pages) fn rows(&self) -> impl Iterator<Item = (Option<usize>, Option<usize>)> {
        self.split.iter().map(|row| (row.original, row.current))
    }

    pub(in crate::pages) fn inline(&self, raw: usize, change: ChangedLine) -> InlineChange<'_> {
        let row = self.anchors[raw];
        self.diff
            .inline_change(self.split[row].replacement_start, change)
    }
}
