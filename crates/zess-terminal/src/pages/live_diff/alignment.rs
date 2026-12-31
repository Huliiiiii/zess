use std::ops::Range;

use zess_git::LineChange;
use zess_text::TextBuffer;

// Ignore whitespace and score the longest common subsequence as a percentage
// of the two lines' average length. Ignore pairs below 50%.
fn similarity(before: &[char], after: &[char], lengths: &mut [usize]) -> usize {
    let total = before.len() + after.len();
    if total == 0 || before.len().min(after.len()) * 4 < total {
        return 0;
    }

    lengths[..=after.len()].fill(0);
    for a in before {
        let mut diagonal = 0;
        for (j, b) in after.iter().enumerate() {
            let above = lengths[j + 1];
            lengths[j + 1] = if a == b {
                diagonal + 1
            } else {
                above.max(lengths[j])
            };
            diagonal = above;
        }
    }
    let common = lengths[after.len()];
    if common * 4 < total {
        0
    } else {
        200 * common / total
    }
}

#[derive(Clone, Copy)]
enum Align {
    Start,
    End,
}

const fn paired_row(old: usize, new: usize) -> LineChange {
    LineChange {
        original: old..old + 1,
        modified: new..new + 1,
    }
}

// Traceback emits runs in reverse order. Keep one-sided rows separate
// so vertical motion can visit deletions isolated by the alignment.
fn push_unmatched(
    output: &mut Vec<LineChange>,
    old: Range<usize>,
    new: Range<usize>,
    align: Align,
) {
    let shared = old.len().min(new.len());
    let (a, b) = match align {
        Align::Start => (old.start, new.start),
        Align::End => (old.end - shared, new.end - shared),
    };
    if a + shared < old.end || b + shared < new.end {
        output.push(LineChange {
            original: a + shared..old.end,
            modified: b + shared..new.end,
        });
    }
    if shared > 0 {
        output.push(LineChange {
            original: a..a + shared,
            modified: b..b + shared,
        });
    }
    if old.start < a || new.start < b {
        output.push(LineChange {
            original: old.start..a,
            modified: new.start..b,
        });
    }
}

fn align_change(
    original: &TextBuffer,
    current: &TextBuffer,
    change: &LineChange,
    remaining: &mut usize,
    output: &mut Vec<LineChange>,
) {
    let old = &change.original;
    let new = &change.modified;
    // Bound both the line matrix and the sum of all character comparisons.
    if *remaining == 0
        || old.is_empty()
        || new.is_empty()
        || old.len() + new.len() == 2
        || old.len() + new.len() > 60
    {
        output.push(change.clone());
        return;
    }

    let old_chars = original.line_to_char(old.end) - original.line_to_char(old.start);
    let new_chars = current.line_to_char(new.end) - current.line_to_char(new.start);
    if old_chars + new_chars > 1024 || old_chars * new_chars > *remaining {
        output.push(change.clone());
        return;
    }

    *remaining -= old_chars * new_chars;

    let lines = |text: &TextBuffer, range: std::ops::Range<usize>| {
        range
            .map(|line| {
                text.rope()
                    .line(line)
                    .chars()
                    .filter(|c| !c.is_whitespace())
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
    };
    let before = lines(original, old.clone());
    let after = lines(current, new.clone());
    let mut lengths = vec![0; new_chars + 1];
    let stride = new.len() + 1;
    let mut scores = vec![0; (old.len() + 1) * stride];
    for (i, a) in before.iter().enumerate() {
        for (j, b) in after.iter().enumerate() {
            let cell = (i + 1) * stride + j + 1;
            let paired = similarity(a, b, &mut lengths) + scores[cell - stride - 1];
            scores[cell] = paired.max(scores[cell - stride]).max(scores[cell - 1]);
        }
    }

    // Trace backwards, dropping later candidates on ties. A single old line
    // should line up with the first of several equally similar new lines.
    let start = output.len();
    let (mut i, mut j) = (old.len(), new.len());
    if scores[i * stride + j] == 0 {
        output.push(change.clone());
        return;
    }
    let (mut old_end, mut new_end) = (old.end, new.end);
    while i > 0 && j > 0 {
        let cell = i * stride + j;
        if scores[cell] == scores[cell - stride] {
            i -= 1;
        } else if scores[cell] == scores[cell - 1] {
            j -= 1;
        } else {
            i -= 1;
            j -= 1;
            let (a, b) = (old.start + i, new.start + j);
            push_unmatched(output, a + 1..old_end, b + 1..new_end, Align::Start);
            output.push(paired_row(a, b));
            old_end = a;
            new_end = b;
        }
    }
    push_unmatched(output, old.start..old_end, new.start..new_end, Align::End);
    output[start..].reverse();
}

pub(super) fn align(
    original: &TextBuffer,
    current: &TextBuffer,
    changes: &[LineChange],
) -> Vec<LineChange> {
    let mut split = Vec::with_capacity(changes.len());
    // Bound the total character comparisons across all replacements in this file.
    let mut remaining = 1_048_576;
    for change in changes {
        align_change(original, current, change, &mut remaining, &mut split);
    }
    split
}
