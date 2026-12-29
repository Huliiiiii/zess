use std::ops::Range;

use imara_diff::{Algorithm, Diff, InternedInput};
use unicode_segmentation::UnicodeSegmentation;

#[derive(Default)]
pub(super) struct WordChanges {
    pub(super) matched_lines: Vec<usize>,
    pub(super) ranges: Vec<Range<usize>>,
}

fn matching_tokens<'a>(
    before: Vec<(usize, &'a str)>,
    after: Vec<(usize, &'a str)>,
) -> Vec<(usize, usize, usize)> {
    if before.is_empty() || after.is_empty() {
        return Vec::new();
    }

    let mut input = InternedInput::default();
    input.update_before(before.iter().map(|&(_, token)| token));
    input.update_after(after.iter().map(|&(_, token)| token));
    let diff = Diff::compute(Algorithm::Histogram, &input);

    let before = (0..).zip(before).filter_map(|(i, token)| {
        if diff.is_removed(i) {
            None
        } else {
            Some(token)
        }
    });
    let after = (0..).zip(after).filter_map(
        |(i, token)| {
            if diff.is_added(i) { None } else { Some(token) }
        },
    );
    before
        .zip(after)
        .map(|((a, token), (b, _))| (a, b, token.len()))
        .collect()
}

fn punctuation(text: &str, reverse: bool) -> Vec<(usize, &str)> {
    let mut tokens: Vec<_> = text
        .split_word_bound_indices()
        .filter(|(_, token)| {
            !token
                .chars()
                .any(|c| c.is_alphanumeric() || c.is_whitespace())
        })
        .collect();
    if reverse {
        tokens.reverse();
    }
    tokens
}

fn matches(
    before: &str,
    after: &str,
    words: &[(usize, usize, usize)],
) -> Vec<(usize, usize, usize)> {
    let mut matches = Vec::new();
    let (mut a, mut b) = (0, 0);
    for (i, j, len) in words
        .iter()
        .copied()
        .chain([(before.len(), after.len(), 0)])
    {
        let left = &before[a..i];
        let right = &after[b..j];
        if left == right {
            matches.push((a, b, left.len() + len));
        } else {
            // Prefer punctuation nearest the next matched word. Otherwise a
            // deleted call can claim the opening parenthesis of a later tuple.
            // After the last word, prefer its own closing punctuation over a later line's.
            let reverse = len > 0;
            let mut punctuation =
                matching_tokens(punctuation(left, reverse), punctuation(right, reverse));
            if reverse {
                punctuation.reverse();
            }
            matches.extend(punctuation.into_iter().map(|(x, y, n)| (a + x, b + y, n)));
            matches.push((i, j, len));
        }
        a = i + len;
        b = j + len;
    }
    matches
}

fn highlighted_ranges(
    text: &str,
    words: impl Iterator<Item = usize>,
    changes: &[Range<usize>],
) -> WordChanges {
    let mut result = WordChanges::default();
    let mut line = 0;
    let mut previous_end = 0;
    let (mut cursor, mut offset) = (0, 0);
    // A matching bracket alone doesn't make a deleted or inserted line a rewrite.
    for word in words {
        if word < previous_end {
            continue;
        }
        line += text[previous_end..word].matches('\n').count();
        result.matched_lines.push(line);
        let line_start = text[previous_end..word]
            .rfind('\n')
            .map_or(previous_end, |i| previous_end + i + 1);
        let start = word - text[line_start..word].trim_start_matches([' ', '\t']).len();
        let end = text[word..].find('\n').map_or(text.len(), |i| word + i);
        previous_end = end;
        let first = changes.partition_point(|change| change.end <= start);
        for change in &changes[first..] {
            if change.start >= end {
                break;
            }
            let mut from = change.start.max(start);
            let mut to = change.end.min(end);
            let part = &text[from..to];
            // Keep changes consisting solely of spaces, such as an extra space in a string.
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                from = to - part.trim_start().len();
                to = from + trimmed.len();
            }
            offset += text[cursor..from].chars().count();
            let next = offset + text[from..to].chars().count();
            result.ranges.push(offset..next);
            cursor = to;
            offset = next;
        }
    }
    result
}

pub(super) fn changed_ranges(before: &str, after: &str) -> (WordChanges, WordChanges) {
    let words = matching_tokens(
        before.unicode_word_indices().collect(),
        after.unicode_word_indices().collect(),
    );
    if words.is_empty() {
        return (WordChanges::default(), WordChanges::default());
    }
    let mut removed = Vec::new();
    let mut added = Vec::new();
    let (mut a, mut b) = (0, 0);
    for (i, j, len) in matches(before, after, &words) {
        let left = &before[a..i];
        let right = &after[b..j];
        let prefix = left
            .graphemes(true)
            .zip(right.graphemes(true))
            .take_while(|(x, y)| x == y)
            .map(|(x, _)| x.len())
            .sum::<usize>();
        let suffix = left[prefix..]
            .graphemes(true)
            .rev()
            .zip(right[prefix..].graphemes(true).rev())
            .take_while(|(x, y)| x == y)
            .map(|(x, _)| x.len())
            .sum::<usize>();
        for (range, ranges) in [
            (a + prefix..i - suffix, &mut removed),
            (b + prefix..j - suffix, &mut added),
        ] {
            if !range.is_empty() {
                ranges.push(range);
            }
        }
        a = i + len;
        b = j + len;
    }
    (
        highlighted_ranges(before, words.iter().map(|&(i, _, _)| i), &removed),
        highlighted_ranges(after, words.iter().map(|&(_, j, _)| j), &added),
    )
}

#[cfg(test)]
mod tests {
    use super::changed_ranges;

    #[test]
    fn joining_lines_preserves_the_tuple_after_a_deleted_call() {
        let before = "let x = f(y);\n(x, Some(a),\n Some(b),\n)\n";
        let after = "(Some(a), Some(b))\n";
        let (removed, added) = changed_ranges(before, after);
        let removed: Vec<_> = removed
            .ranges
            .into_iter()
            .map(|range| &before[range])
            .collect();
        assert_eq!(removed, ["x,", ","]);
        assert!(added.ranges.is_empty());
    }

    #[test]
    fn rewrapping_a_call_does_not_highlight_indentation() {
        let before = "let result =\n    call(one, two);\n";
        let after = "let result = call(\n    one,\n    two);\n";

        let (removed, added) = changed_ranges(before, after);
        assert!(removed.ranges.is_empty());
        assert!(added.ranges.is_empty());
    }

    #[test]
    fn highlights_extra_space_inside_a_string_in_character_offsets() {
        let (removed, added) = changed_ranges(r#""你 好""#, r#""你  好""#);
        assert!(removed.ranges.is_empty());
        assert_eq!(added.ranges.len(), 1);
        assert_eq!(added.ranges[0], 3..4);
    }
}
