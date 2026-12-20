use std::ops::Range;

use imara_diff::{Algorithm, Diff, InternedInput};
use zess_git::LineChange;
use zess_text::TextBuffer;

use super::{AlignedChange, words};

#[derive(Default)]
pub(super) struct SectionDiff {
    pub changes: Vec<AlignedChange>,
    pub split_deletions: Vec<AlignedChange>,
    pub removed: Vec<Range<usize>>,
    pub added: Vec<Range<usize>>,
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
        for change in changes {
            let group = &change.lines;
            if !is_replacement(group) {
                edits.push(group.clone());
                continue;
            }

            let before = source(original, &group.original);
            let after = source(current, &group.modified);
            let mut input = InternedInput::default();
            input.update_before(lines(&before));
            input.update_after(lines(&after));
            let diff = Diff::compute(Algorithm::Histogram, &input);
            for hunk in diff.hunks() {
                let old = group.original.start + hunk.before.start as usize
                    ..group.original.start + hunk.before.end as usize;
                let new = group.modified.start + hunk.after.start as usize
                    ..group.modified.start + hunk.after.end as usize;
                edits.push(LineChange {
                    original: old,
                    modified: new,
                });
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
        result.changes = AlignedChange::project(edits);
        result
    }
}
