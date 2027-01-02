use std::{
    collections::BTreeMap,
    ops::{Range, RangeInclusive},
    rc::Rc,
};

use imara_diff::{Algorithm, Diff, InternedInput};
use zess_git::LineChange;
use zess_text::TextBuffer;

use super::{AlignedChange, SectionSource, alignment, words};
use crate::presentation::{ChangedLine, InlineChange};

#[derive(Default)]
pub(super) struct SectionDiff {
    pub changes: Vec<AlignedChange>,
    pub split: Rc<[AlignedChange]>,
    pub split_deletions: Vec<AlignedChange>,
    // Each key is the original line, shared by the split and unified projections.
    indentation: BTreeMap<usize, IndentationChange>,
    removed: words::WordChanges,
    added: words::WordChanges,
}

struct IndentationChange {
    removed: Range<usize>,
    added: Range<usize>,
    highlight_shift: usize,
}

impl IndentationChange {
    fn between(
        original: &TextBuffer,
        old: usize,
        current: &TextBuffer,
        new: usize,
    ) -> Option<(Self, RangeInclusive<usize>)> {
        let indent = |c: &char| matches!(c, ' ' | '\t');
        let before = original.rope().line(old);
        let after = current.rope().line(new);
        let old_len = before.chars().take_while(indent).count();
        let new_len = after.chars().take_while(indent).count();
        let prefix = before
            .chars()
            .zip(after.chars())
            .take(old_len.min(new_len))
            .take_while(|(a, b)| a == b)
            .count();
        if prefix == old_len && prefix == new_len {
            return None;
        }

        let suffix = before
            .chars_at(old_len)
            .reversed()
            .zip(after.chars_at(new_len).reversed())
            .take(old_len.min(new_len))
            .take_while(|(a, b)| a == b)
            .count();
        // When the common prefix and suffix overlap, several positions describe
        // the same edit. Keep those choices until we see the whole shifted block.
        let shared = (prefix + suffix).min(old_len.min(new_len));
        let old_start = original.line_to_char(old) + prefix;
        let new_start = current.line_to_char(new) + prefix;
        let change = Self {
            removed: old_start..old_start + (old_len - shared),
            added: new_start..new_start + (new_len - shared),
            highlight_shift: 0,
        };
        Some((change, shared - suffix..=prefix))
    }

    const fn highlight(&self, side: ChangedLine) -> Range<usize> {
        let range = match side {
            ChangedLine::Deleted => &self.removed,
            ChangedLine::Added => &self.added,
        };
        range.start - self.highlight_shift..range.end - self.highlight_shift
    }
}

fn source(text: &TextBuffer, lines: &Range<usize>) -> String {
    text.rope()
        .slice(text.line_to_char(lines.start)..text.line_to_char(lines.end))
        .to_string()
}

fn lines(text: &str, count: usize) -> impl Iterator<Item = &str> {
    // A range that includes the final empty line has no separator for that line.
    text.split_inclusive('\n')
        .chain([""])
        .take(count)
        .map(|line| line.trim_start_matches([' ', '\t']))
}

pub(super) fn is_replacement(lines: &LineChange) -> bool {
    !lines.original.is_empty() && !lines.modified.is_empty()
}

impl SectionDiff {
    pub(super) fn inline_change(
        &self,
        replacement: Option<usize>,
        line: usize,
        change: ChangedLine,
    ) -> InlineChange<'_> {
        if let Some(pair) = replacement.and_then(|line| self.indentation.get(&line)) {
            return InlineChange::Indentation(pair.highlight(change));
        }
        let edits = match change {
            ChangedLine::Deleted => &self.removed,
            ChangedLine::Added => &self.added,
        };
        if edits.matched_lines.binary_search(&line).is_ok() {
            InlineChange::Replacement(&edits.ranges)
        } else {
            InlineChange::Words(&[])
        }
    }

    fn align_indentation(
        &mut self,
        original: &TextBuffer,
        current: &TextBuffer,
        old: Range<usize>,
        new: usize,
        projected: &mut Vec<LineChange>,
    ) {
        let mut pairs = old
            .zip(new..)
            .filter_map(|(left, right)| {
                let (change, offsets) = IndentationChange::between(original, left, current, right)?;
                projected.push(LineChange {
                    original: left..left + 1,
                    modified: right..right + 1,
                });
                Some((left, change, offsets))
            })
            .collect::<Vec<_>>();
        for block in pairs.chunk_by_mut(|(a, before, _), (b, after, _)| {
            a + 1 == *b
                && before.removed.len() == after.removed.len()
                && before.added.len() == after.added.len()
        }) {
            let column = block
                .iter()
                .map(|(_, _, offsets)| *offsets.end())
                .min()
                .expect("each indentation block contains a changed line");
            // Align only the paint. Switching sides still follows the source positions.
            for (_, change, offsets) in block {
                change.highlight_shift = offsets.end() - column.max(*offsets.start());
            }
        }
        self.indentation
            .extend(pairs.into_iter().map(|(line, change, _)| (line, change)));
    }

    fn project_lines(
        &mut self,
        original: &TextBuffer,
        current: &TextBuffer,
        changes: &[AlignedChange],
        edits: &mut Vec<LineChange>,
    ) -> Vec<LineChange> {
        let mut projected = Vec::new();
        for change in changes {
            let group = &change.lines;
            if !is_replacement(group) {
                projected.push(group.clone());
                edits.push(group.clone());
                continue;
            }

            let before = source(original, &group.original);
            let after = source(current, &group.modified);
            let mut input = InternedInput::default();
            input.update_before(lines(&before, group.original.len()));
            input.update_after(lines(&after, group.modified.len()));
            let diff = Diff::compute(Algorithm::Histogram, &input);
            let mut hunks = diff.hunks();
            let mut old = group.original.start;
            let mut new = group.modified.start;
            loop {
                let hunk = hunks.next();
                let end = hunk.as_ref().map_or(group.original.end, |hunk| {
                    group.original.start + hunk.before.start as usize
                });
                self.align_indentation(original, current, old..end, new, &mut projected);
                new += end - old;
                old = end;
                let Some(hunk) = hunk else { break };
                let lines = LineChange {
                    original: old..group.original.start + hunk.before.end as usize,
                    modified: new..group.modified.start + hunk.after.end as usize,
                };
                old = lines.original.end;
                new = lines.modified.end;
                projected.push(lines.clone());
                edits.push(lines);
            }
        }
        projected
    }

    pub(super) fn split_changes(
        original: &TextBuffer,
        current: &TextBuffer,
        changes: &[AlignedChange],
    ) -> Vec<AlignedChange> {
        let projected = Self::default().project_lines(original, current, changes, &mut Vec::new());
        AlignedChange::project(alignment::align(original, current, &projected))
    }

    pub(super) fn new(
        original: &TextBuffer,
        current: &TextBuffer,
        changes: &[AlignedChange],
        combined: bool,
    ) -> Self {
        let mut result = Self::default();
        let mut edits = Vec::new();
        let projected = result.project_lines(original, current, changes, &mut edits);
        // A shared blank line can separate a deletion from a rewritten return
        // value. Match words across it without moving the line or its Git marker.
        for group in edits.chunk_by(|a, b| {
            !combined
                && is_replacement(a)
                && is_replacement(b)
                && a.original.end + 1 == b.original.start
                && original
                    .rope()
                    .line(a.original.end)
                    .chars()
                    .all(char::is_whitespace)
        }) {
            let first = &group[0];
            if !is_replacement(first) {
                continue;
            }
            let last = &group[group.len() - 1];
            let (removed, added) = words::changed_ranges(
                &source(original, &(first.original.start..last.original.end)),
                &source(current, &(first.modified.start..last.modified.end)),
            );
            for (changes, text, line, output) in [
                (removed, original, first.original.start, &mut result.removed),
                (added, current, first.modified.start, &mut result.added),
            ] {
                let start = text.line_to_char(line);
                output
                    .matched_lines
                    .extend(changes.matched_lines.into_iter().map(|i| line + i));
                output.ranges.extend(
                    changes
                        .ranges
                        .into_iter()
                        .map(|r| start + r.start..start + r.end),
                );
            }
        }
        let split = alignment::align(original, current, &projected);
        // The right column visits deletions isolated by line alignment, but
        // skips padding within a replacement that still spans both sources.
        result.split_deletions = AlignedChange::project(
            split
                .iter()
                .filter(|lines| lines.modified.is_empty())
                .cloned()
                .collect(),
        );
        result.split = AlignedChange::project(split).into();
        result.changes = AlignedChange::project(projected);
        result
    }

    pub(super) fn paired_position(
        &self,
        source: SectionSource,
        line: usize,
        position: usize,
    ) -> Option<usize> {
        let index = self
            .changes
            .partition_point(|change| source.comparison_ranges(&change.lines).0.end <= line);
        let change = &self.changes.get(index)?.lines;
        if !is_replacement(change) {
            return None;
        }
        let pair = self.indentation.get(&change.original.start)?;
        let (lines, _) = source.comparison_ranges(change);
        if !lines.contains(&line) {
            return None;
        }
        let (from, to) = match source {
            SectionSource::Baseline => (&pair.removed, &pair.added),
            SectionSource::Current => (&pair.added, &pair.removed),
        };
        let target = if position < from.start {
            to.start - (from.start - position)
        } else if position < from.end {
            to.start + (position - from.start).min(to.len())
        } else {
            to.end + (position - from.end)
        };
        Some(target)
    }
}
