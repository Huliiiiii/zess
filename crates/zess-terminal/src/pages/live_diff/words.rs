use std::ops::Range;

use imara_diff::{Algorithm, Diff, InternedInput};
use unicode_segmentation::UnicodeSegmentation;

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

fn punctuation(text: &str) -> Vec<(usize, &str)> {
    text.split_word_bound_indices()
        .rev()
        .filter(|(_, token)| {
            !token
                .chars()
                .any(|c| c.is_alphanumeric() || c.is_whitespace())
        })
        .collect()
}

fn matches(before: &str, after: &str) -> Vec<(usize, usize, usize)> {
    let words = matching_tokens(
        before.unicode_word_indices().collect(),
        after.unicode_word_indices().collect(),
    );
    let mut matches = Vec::new();
    let (mut a, mut b) = (0, 0);
    for (i, j, len) in words.into_iter().chain([(before.len(), after.len(), 0)]) {
        let left = &before[a..i];
        let right = &after[b..j];
        if left == right {
            matches.push((a, b, left.len() + len));
        } else {
            // Prefer punctuation nearest the next matched word. Otherwise a
            // deleted call can claim the opening parenthesis of a later tuple.
            let punctuation = matching_tokens(punctuation(left), punctuation(right));
            matches.extend(
                punctuation
                    .into_iter()
                    .rev()
                    .map(|(x, y, n)| (a + x, b + y, n)),
            );
            matches.push((i, j, len));
        }
        a = i + len;
        b = j + len;
    }
    matches
}

pub(super) fn changed_ranges(before: &str, after: &str) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    let mut removed = Vec::new();
    let mut added = Vec::new();
    let (mut a, mut b) = (0, 0);
    let (mut old_offset, mut new_offset) = (0, 0);
    for (i, j, len) in matches(before, after) {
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
            .map(|(x, _)| x.chars().count())
            .sum::<usize>();
        let prefix = left[..prefix].chars().count();
        let matched = before[i..i + len].chars().count();
        for (gap, offset, ranges) in [
            (left, &mut old_offset, &mut removed),
            (right, &mut new_offset, &mut added),
        ] {
            let end = *offset + gap.chars().count();
            let range = *offset + prefix..end - suffix;
            if !range.is_empty() {
                ranges.push(range);
            }
            *offset = end + matched;
        }
        a = i + len;
        b = j + len;
    }
    (removed, added)
}

#[cfg(test)]
mod tests {
    use super::changed_ranges;

    #[test]
    fn joining_lines_preserves_the_tuple_after_a_deleted_call() {
        let before = "let x = f(y);\n(x, Some(a),\n Some(b),\n)\n";
        let after = "(Some(a), Some(b))\n";
        let (removed, added) = changed_ranges(before, after);
        let removed: Vec<_> = removed.into_iter().map(|range| &before[range]).collect();
        assert_eq!(removed, ["let x = f(y);\n", "x, ", "\n", ",\n"]);
        assert!(added.is_empty());
    }

    #[test]
    fn highlights_extra_space_inside_a_string_in_character_offsets() {
        let (removed, added) = changed_ranges(r#""你 好""#, r#""你  好""#);
        assert!(removed.is_empty());
        assert_eq!(added.len(), 1);
        assert_eq!(added[0], 3..4);
    }
}
