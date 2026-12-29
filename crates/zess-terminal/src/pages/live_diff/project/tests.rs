use hegel::{TestCase, generators as gs};

use super::*;

#[hegel::test(derandomize = true)]
fn split_background_spans_each_side_from_its_first_to_last_line_in_a_hunk(tc: TestCase) {
    let mut hunks = Vec::new();
    let mut runs = Vec::new();
    let mut expected = Vec::new();
    let (mut old, mut new) = (0_usize, 0_usize);
    for _ in 0..tc.draw(gs::integers::<usize>().max_value(6)) {
        for _ in 0..tc.draw(gs::integers::<usize>().max_value(3)) {
            expected.push(([Some(old), Some(new)], None, [false; 2]));
            old += 1;
            new += 1;
        }
        let (start, left, right) = (expected.len(), old, new);
        let lengths: Vec<(usize, usize)> = tc.draw(
            gs::vecs(gs::sampled_from(vec![
                (0, 1),
                (1, 0),
                (1, 1),
                (3, 0),
                (0, 2),
                (1, 4),
                (3, 2),
            ]))
            .min_size(1)
            .max_size(8),
        );
        for (removed, added) in lengths {
            // An identical pair inside a replacement can disappear from the aligned edits.
            if (removed, added) != (1, 1) || tc.draw(gs::booleans()) {
                runs.push(LineChange {
                    original: old..old + removed,
                    modified: new..new + added,
                });
            }
            for i in 0..removed.max(added) {
                let lines = [
                    (i < removed).then_some(old + i),
                    (i < added).then_some(new + i),
                ];
                expected.push((lines, Some(hunks.len()), [false; 2]));
            }
            old += removed;
            new += added;
        }
        hunks.push(LineChange {
            original: left..old,
            modified: right..new,
        });

        // Read the displayed source rows directly, without using insertion points.
        let block = &mut expected[start..];
        for side in 0..2 {
            let mut positions = block
                .iter()
                .enumerate()
                .filter_map(|(row, (lines, _, _))| lines[side].is_some().then_some(row));
            if let Some(first) = positions.next() {
                let last = positions.next_back().unwrap_or(first);
                for (_, _, background) in &mut block[first..=last] {
                    background[side] = true;
                }
            }
        }
    }

    let hunks = AlignedChange::project(hunks);
    let runs = AlignedChange::project(runs);
    for (row, (lines, hunk, background)) in expected.into_iter().enumerate() {
        let actual = SectionRow::project(&runs, &hunks, row, Layout::Split);
        let sources = [actual.original, actual.current];
        assert_eq!((sources, actual.hunk), (lines, hunk), "row {row}");
        let painted =
            sources.map(|line| actual.hunk.is_some() && (line.is_some() || actual.interior_gap));
        assert_eq!(painted, background, "row {row}");
    }
}
