use std::{collections::BTreeMap, ops::Range};

use imara_diff::{Algorithm, Diff, InternedInput};
use zess_git::LineChange;
use zess_text::TextBuffer;

use super::{AlignedChange, SectionSource, words};

#[derive(Default)]
pub(super) struct SectionDiff {
    pub changes: Vec<AlignedChange>,
    pub split_deletions: Vec<AlignedChange>,
    // Each key is the index of a one-line replacement in changes.
    pub indentation: BTreeMap<usize, IndentationChange>,
    pub removed: Vec<Range<usize>>,
    pub added: Vec<Range<usize>>,
}

pub(super) struct IndentationChange {
    pub removed: Range<usize>,
    pub added: Range<usize>,
}

impl IndentationChange {
    fn between(
        original: &TextBuffer,
        old: usize,
        current: &TextBuffer,
        new: usize,
    ) -> Option<Self> {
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
            .take(old_len.min(new_len) - prefix)
            .take_while(|(a, b)| a == b)
            .count();
        let old_start = original.line_to_char(old);
        let new_start = current.line_to_char(new);
        Some(Self {
            removed: old_start + prefix..old_start + old_len - suffix,
            added: new_start + prefix..new_start + new_len - suffix,
        })
    }
}

fn source(text: &TextBuffer, lines: &Range<usize>) -> String {
    text.rope()
        .slice(text.line_to_char(lines.start)..text.line_to_char(lines.end))
        .to_string()
}

fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.split_inclusive('\n')
        .map(|line| line.trim_start_matches([' ', '\t']))
}

pub(super) fn is_replacement(lines: &LineChange) -> bool {
    !lines.original.is_empty() && !lines.modified.is_empty()
}

impl SectionDiff {
    pub(super) fn new(
        original: &TextBuffer,
        current: &TextBuffer,
        changes: &[AlignedChange],
        combined: bool,
    ) -> Self {
        let mut result = Self::default();
        let mut edits = Vec::new();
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
            input.update_before(lines(&before));
            input.update_after(lines(&after));
            let diff = Diff::compute(Algorithm::Histogram, &input);
            let mut hunks = diff.hunks();
            let mut old = group.original.start;
            let mut new = group.modified.start;
            loop {
                let hunk = hunks.next();
                let end = hunk.as_ref().map_or(group.original.end, |hunk| {
                    group.original.start + hunk.before.start as usize
                });
                // Each pair matched after trimming occupies one split row and
                // two unified rows only when the original indentation differs.
                while old < end {
                    if let Some(change) = IndentationChange::between(original, old, current, new) {
                        result.indentation.insert(projected.len(), change);
                        projected.push(LineChange {
                            original: old..old + 1,
                            modified: new..new + 1,
                        });
                    }
                    old += 1;
                    new += 1;
                }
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
            for (ranges, start, output) in [
                (
                    removed,
                    original.line_to_char(first.original.start),
                    &mut result.removed,
                ),
                (
                    added,
                    current.line_to_char(first.modified.start),
                    &mut result.added,
                ),
            ] {
                output.extend(ranges.into_iter().map(|r| start + r.start..start + r.end));
            }
        }
        // The right column visits current lines and pure deletions. Replacement
        // padding has no text, even when indentation alignment splits the hunk.
        result.split_deletions = AlignedChange::project(
            changes
                .iter()
                .filter(|change| change.lines.modified.is_empty())
                .map(|change| change.lines.clone())
                .collect(),
        );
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
        let pair = self.indentation.get(&index)?;
        let (lines, _) = source.comparison_ranges(&self.changes[index].lines);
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
