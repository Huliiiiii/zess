use super::*;

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The publications build on the preceding worktree revisions so the test can distinguish applicable deltas from a gap that requires a snapshot."
)]
fn git_deltas_preserve_remote_paths_and_request_a_snapshot_only_after_a_gap() {
    use zess_git::{GitLineCountPhase, GitWorktreeUpdate, LineStats};

    let mut workbench = Workbench::default();
    let state = SessionSnapshot::default();
    let (sidebar, sidebar_generation) = open_git_sidebar(&mut workbench, &state);
    let mut untracked = git_worktree_snapshot(
        &state,
        &["new.txt", "other.txt"],
        &[],
        &["new.txt", "other.txt"],
    );
    untracked.entries[0].status = zess_git::WorktreeEntryStatus::Untracked;
    untracked.line_counts = GitLineCountPhase::Pending;
    let publish = |workbench: &mut Workbench, snapshot| {
        workbench
            .apply_resource(
                ResourceUpdate {
                    subscription_id: sidebar,
                    generation: sidebar_generation,
                    kind: ResourceUpdateKind::Page,
                    document_scoped: false,
                    cache: zess_protocol::resource::ResourceCacheUpdate::default(),
                    metadata: Some(git_sidebar_metadata()),
                    document: None,
                    output: PluginOutput {
                        display: Some(Display::default()),
                        git_worktree: Some(snapshot),
                        ..Default::default()
                    },
                },
                &state,
            )
            .unwrap();
    };
    publish(
        &mut workbench,
        GitWorktreeUpdate::Snapshot(untracked.clone()),
    );

    let mut added = git_worktree_snapshot(
        &state,
        &["new.txt", "other.txt"],
        &["new.txt"],
        &["other.txt"],
    );
    added.entries[0].status = zess_git::WorktreeEntryStatus::Tracked {
        index: zess_git::TrackedChange::Added,
        worktree: zess_git::TrackedChange::Unmodified,
    };
    added.line_counts = GitLineCountPhase::Pending;
    let stage_delta = added.delta_from(&untracked).unwrap();
    assert_eq!(stage_delta.upserted.len(), 1);
    publish(&mut workbench, GitWorktreeUpdate::Delta(stage_delta));

    let mut old_counts = untracked.clone();
    old_counts.line_counts = GitLineCountPhase::Complete;
    old_counts.entries[0].line_stats = Some(LineStats {
        additions: 99,
        deletions: 0,
    });
    publish(
        &mut workbench,
        GitWorktreeUpdate::Delta(old_counts.delta_from(&untracked).unwrap()),
    );
    let git = workbench.git.as_ref().unwrap();
    assert!(
        git.pages
            .git_sidebar_selection_has_changes(DiffSide::Staged)
    );
    assert!(
        !git.pages
            .git_sidebar_selection_has_changes(DiffSide::Unstaged)
    );
    let frame = workbench.render(&state, 100, 18).unwrap();
    let (_, row) = hit(&frame, "new.txt");
    assert!(
        frame.rows[usize::from(row)]
            .spans
            .iter()
            .any(|span| span.text == "A")
    );
    assert!(
        !frame.rows[usize::from(row)]
            .spans
            .iter()
            .any(|span| span.text == "+99")
    );
    hit(&frame, "other.txt");
    let recoveries = |workbench: &Workbench| {
        workbench
            .pages
            .take_requests()
            .into_iter()
            .filter_map(|message| match message {
                ClientMessage::Resource {
                    request: ResourceRequest::GitWorktree { subscription_id },
                } => Some(subscription_id),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert!(recoveries(&workbench).is_empty());

    let mut counted = added.clone();
    counted.line_counts = GitLineCountPhase::Complete;
    counted.entries[0].line_stats = Some(LineStats {
        additions: 7,
        deletions: 0,
    });
    publish(
        &mut workbench,
        GitWorktreeUpdate::Delta(counted.delta_from(&added).unwrap()),
    );

    let frame = workbench.render(&state, 100, 18).unwrap();
    assert_eq!(hit(&frame, "+7  -0").1, hit(&frame, "new.txt").1);

    comparison_reads(&workbench);
    let mut same_status = counted.clone();
    same_status.scan = zess_git::GitStatusRevision::next();
    let mut rewritten = same_status.delta_from(&counted).unwrap();
    assert!(rewritten.upserted.is_empty());
    rewritten.changed_comparisons.push("new.txt".into());
    publish(&mut workbench, GitWorktreeUpdate::Delta(rewritten.clone()));
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(read.3.path, "new.txt");
    publish(&mut workbench, GitWorktreeUpdate::Delta(rewritten));
    assert!(comparison_reads(&workbench).is_empty());

    let predecessor = git_worktree_snapshot(&state, &["other.txt"], &[], &["other.txt"]);
    let latest = git_worktree_snapshot(&state, &["other.txt"], &["other.txt"], &[]);
    let gap = latest.delta_from(&predecessor).unwrap();
    for _ in 0..2 {
        publish(&mut workbench, GitWorktreeUpdate::Delta(gap.clone()));
    }
    assert_eq!(recoveries(&workbench), [sidebar]);
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:new.txt")
    );
    let frame = workbench.render(&state, 100, 18).unwrap();
    hit(&frame, "new.txt");
    publish(&mut workbench, GitWorktreeUpdate::Snapshot(latest));
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:other.txt")
    );
    assert!(recoveries(&workbench).is_empty());
}

#[test]
fn split_diff_pairs_a_rewritten_signature_after_inserted_comments() {
    let (mut workbench, mut state) = open_project_diff_for(&["example.rs"]);
    state.styles = diff_styles();
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let before = "impl<B, K: InputRecord> RegisterParameters<B> for K";
    let after = "impl<I, K: InputRecord> RegisterParameters<I> for K";
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        &format!(
            "// Quantify the borrow of the fields independently of any lifetime in the input record.\n{before}\n"
        ),
        &format!(
            "// Quantify over field borrows independently of any lifetimes in `K`.\n// Since `K::Values<'a>` requires `K: 'a`, using it under `for<'a>` would\n// require `K: 'static` and rule out records that borrow local data.\n{after}\n"
        ),
    );
    project_frame_with_deletion_at_height(&mut workbench, &state, "impl<B", 28);
    let frame = workbench.render(&state, 280, 12).unwrap();
    let (left, first) = hit(&frame, "// Quantify the");
    assert_eq!(hit(&frame, "// Quantify over").1, first);
    for (row, comment) in [(first + 1, "// Since"), (first + 2, "// require")] {
        assert_eq!(hit(&frame, comment).1, row);
        assert!(span_at(&frame, left, row).text.trim().is_empty());
    }
    for (signature, body, word) in [
        (before, "diff.deleted", "diff.deleted.word"),
        (after, "diff.added", "diff.added.word"),
    ] {
        let (x, y) = hit(&frame, signature);
        assert_eq!(y, first + 3);
        for (offset, _) in (0u16..).zip(signature.chars()) {
            let role = if matches!(offset, 5 | 43) { word } else { body };
            assert_diff_background(&frame, x + offset, y, role);
        }
    }

    mouse(&mut workbench, &state, &frame, MouseKind::Press, before);
    workbench.key("g", &state, frame.width).unwrap();
    let effects = workbench.key("space", &state, frame.width).unwrap();
    assert!(matches!(
        effects.as_slice(),
        [Effect::DocumentJump {
            action: CommandAction::OpenComparisonSource { line: 3, .. },
            ..
        }]
    ));
}

#[test]
fn split_diff_aligns_both_prefixes_against_the_first_matching_line() {
    let long = "aaaa\nbbbb\ncccc\n\ndddd\neeee\nffff\ntarget(old)\nsame\n";
    let short = "xxxx\nyyyy\nzzzz\ntarget(new)\nsame\n";
    for (old, new) in [(long, short), (short, long)] {
        let (mut workbench, mut state) = open_project_diff_for(&["note.txt"]);
        state.styles = diff_styles();
        let [read] = comparison_reads(&workbench).try_into().unwrap();
        publish_project_file(&mut workbench, &state, &read, 7, old, new);
        let frame = project_frame_with_deletion_at_height(&mut workbench, &state, "target(", 18);
        let (_, start) = hit(&frame, "aaaa");
        let row = |y: u16| fixtures::row_text(&frame.rows[usize::from(y)]);
        let divider = u16::try_from(row(start).rsplit_once('│').unwrap().0.width()).unwrap();
        for (source, column, role) in [
            (old, divider - 1, "diff.deleted"),
            (new, frame.width - 1, "diff.added"),
        ] {
            let first = if source == short { start + 4 } else { start };
            for y in start..first {
                assert_diff_background(&frame, column, y, "diff.filler");
            }
            for (y, line) in (first..start + 8).zip(source.lines()) {
                if !line.is_empty() {
                    assert_eq!(hit(&frame, line).1, y);
                }
                assert_diff_background(&frame, column, y, role);
            }
        }
        assert_eq!(row(start + 8).matches("same").count(), 2);

        let (left, expected) = if old == long {
            ("eeee", 1)
        } else {
            ("yyyy", 5)
        };
        mouse(&mut workbench, &state, &frame, MouseKind::Press, left);
        let effects = command(&mut workbench, &state, "preview.open-source");
        assert!(matches!(
            effects.as_slice(),
            [Effect::DocumentJump { action: CommandAction::OpenComparisonSource { line, .. }, .. }] if *line == expected
        ));
    }
}

#[test]
fn opening_source_follows_the_split_row_without_matching_lines() {
    for count in [0, 30] {
        let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
        let [read] = comparison_reads(&workbench).try_into().unwrap();
        let old = format!("aaaa\nbbbb\n{}", "cccc\n".repeat(count));
        let new = format!("xxxx\nyyyy\n{}", "zzzz\n".repeat(count));
        publish_project_file(&mut workbench, &state, &read, 7, &old, &new);
        let frame = project_frame_with_deletion(&mut workbench, &state, "bbbb");
        assert_eq!(hit(&frame, "bbbb").1, hit(&frame, "yyyy").1);
        mouse(&mut workbench, &state, &frame, MouseKind::Press, "bbbb");
        let effects = command(&mut workbench, &state, "preview.open-source");
        assert!(matches!(
            effects.as_slice(),
            [Effect::DocumentJump {
                action: CommandAction::OpenComparisonSource { line: 1, .. },
                ..
            }]
        ));
    }
}

#[test]
fn split_diff_shares_rows_between_a_rewritten_condition_and_its_body() {
    let before = "else {\n    return Err(first);\n};\nlet Item(v) = item else {\n    return Err(second);\n};\n\n    accept(v);\n";
    let after = "&& let Item(v) = item\n{\n        accept(v);\n";
    for (old, new) in [(before, after), (after, before)] {
        let (mut workbench, mut state) = open_project_diff_for(&["example.rs"]);
        state.styles = diff_styles();
        let [read] = comparison_reads(&workbench).try_into().unwrap();
        publish_project_file(&mut workbench, &state, &read, 7, old, new);
        let frame = project_frame_with_deletion_at_height(&mut workbench, &state, "Item(v)", 16);
        let (text, condition) = hit(&frame, "&& let");
        let (_, body) = hit(&frame, "accept(v)");
        let row = |y: u16| fixtures::row_text(&frame.rows[usize::from(y)]);
        assert!(row(condition).contains("item else"));
        assert_eq!(row(body).matches("accept(v)").count(), 2);
        let divider = u16::try_from(row(condition).rsplit_once('│').unwrap().0.width()).unwrap();
        for y in condition..=body {
            assert_diff_background(&frame, divider - 1, y, "diff.deleted");
            assert_diff_background(&frame, frame.width - 1, y, "diff.added");
        }
        assert_eq!(body - condition, 4);
        assert!(row(condition + 1).contains("return Err(second)"));
        assert!(row(condition + 1).contains('{'));
        let role = if new == before {
            "diff.deleted"
        } else {
            "diff.added"
        };
        let marker = assert_diff_gutter(&frame, text, condition, role);
        // The short side has a marker, a gap, a single digit and a space.
        assert_eq!(span_at(&frame, text - 4, condition + 2), marker);
        assert_diff_background(&frame, text - 1, condition + 2, role);
    }
}

#[test]
fn project_diff_wraps_both_columns_without_moving_the_following_line_or_edit_target() {
    let (mut workbench, mut state) = open_project_diff_for(&["note.txt"]);
    state.styles = diff_styles();
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let long = format!("right {} last\ncontext\n", "a".repeat(106));
    publish_project_file(&mut workbench, &state, &read, 7, "left\ncontext\n", &long);
    let frame = project_frame_with_deletion(&mut workbench, &state, "left");
    let (x, first) = hit(&frame, "left");
    let (end, last) = hit(&frame, "last");
    assert!(last > first);
    assert_eq!(
        fixtures::row_text(&frame.rows[usize::from(last + 1)])
            .matches("context")
            .count(),
        2
    );
    for y in first + 1..=last {
        let text = fixtures::row_text(&frame.rows[usize::from(y)]);
        assert_eq!(text.matches("↪ ").count(), 1);
        assert_diff_background(&frame, x, y, "diff.filler");
        assert_diff_background(&frame, end, y, "diff.added");
    }
    for kind in [MouseKind::Press, MouseKind::Release] {
        mouse(&mut workbench, &state, &frame, kind, "last");
    }
    let pane = workbench.active_pane().unwrap();
    assert_eq!(
        workbench.documents.position(7, pane.view_id),
        Some((0, 113))
    );
    let wide = workbench.render(&state, 400, 12).unwrap();
    assert_eq!(hit(&wide, "last").1, hit(&wide, "left").1);
    assert_eq!(wide.cursor, Some(hit(&wide, "last")));
    command(&mut workbench, &state, "git.diff.layout.unified");
    let unified = workbench.render(&state, 100, 12).unwrap();
    assert!(hit(&unified, "last").1 > hit(&unified, "right").1);
    assert_eq!(unified.cursor, Some(hit(&unified, "last")));
    assert_eq!(hit(&unified, "↪ ").1, hit(&unified, "last").1);
    mouse(&mut workbench, &state, &unified, MouseKind::Press, "right");
    state.text_options = json!({"soft-wrap": false});
    let unwrapped = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&unwrapped, "context").1, hit(&unwrapped, "left").1 + 2);
}

#[test]
fn project_diff_wraps_keep_the_hunk_background_on_indicators_and_interior_padding() {
    let (mut workbench, mut state) = open_project_diff_for(&["note.txt"]);
    state.styles = diff_styles();
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let before = format!(
        "let value = {} + suffix;\nshort\nold ending\n",
        "x".repeat(60)
    );
    let after = format!(
        "let value = {} + suffix;\n{}\nnew ending\n",
        "y".repeat(60),
        "z".repeat(60)
    );
    publish_project_file(&mut workbench, &state, &read, 7, &before, &after);
    let frame = project_frame_with_deletion(&mut workbench, &state, "let value");
    let (left, y) = hit(&frame, "↪ ");
    let text = fixtures::row_text(&frame.rows[usize::from(y)]);
    let right = u16::try_from(text[..text.rfind("↪ ").unwrap()].width()).unwrap();
    assert_diff_background(&frame, left, y, "diff.deleted");
    assert_diff_background(&frame, left + 2, y, "diff.deleted.word");
    assert_diff_background(&frame, right, y, "diff.added");
    assert_diff_background(&frame, right + 2, y, "diff.added.word");
    let (x, short) = hit(&frame, "short");
    let (_, end) = hit(&frame, "old ending");
    assert!(end > short + 1);
    for gap in short + 1..end {
        assert_diff_background(&frame, x, gap, "diff.deleted");
    }
}

#[test]
fn split_diff_keeps_the_hunk_background_on_realigned_blank_lines() {
    let (mut workbench, mut state) = open_project_diff_for(&["note.txt"]);
    state.styles = diff_styles();
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "before\n\nalpha\nsame\nalpha\n",
        "after\nsame\n\nafter\nsame\n",
    );
    let frame = project_frame_with_deletion(&mut workbench, &state, "before");
    let (left, first) = hit(&frame, "before");
    let (right, _) = hit(&frame, "after");
    // The first "same" is inserted. The second is context between two hunks.
    assert_diff_background(&frame, left, first + 1, "diff.deleted");
    assert_diff_background(&frame, right, first + 1, "diff.added");
    let blank = first + 2;
    let row = fixtures::row_text(&frame.rows[usize::from(blank)]);
    let divider = u16::try_from(row.rsplit_once('│').unwrap().0.width()).unwrap();
    for column in left..divider {
        assert_diff_background(&frame, column, blank, "diff.deleted");
    }
    for column in right..frame.width {
        assert_diff_background(&frame, column, blank, "diff.added");
    }
    for column in [left, right] {
        assert!(span_at(&frame, column, blank + 2).style.is_empty());
    }
}

#[test]
fn project_diff_matches_return_values_across_a_blank_line() {
    let (mut workbench, mut state) = open_project_diff_for(&["example.rs"]);
    state.styles = diff_styles();
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "let snapshot = load();\n\n(snapshot, Some(id),\n Some(history))\n",
        "(Some(id), Some(history))\n\nlet snapshot = load_all();\n",
    );
    let frame = project_frame_with_deletion(&mut workbench, &state, "let snapshot = load();");
    let (x, y) = hit(&frame, "(Some(id), Some(history))");
    assert_diff_background(&frame, x + 1, y, "diff.added");
    let (x, y) = hit(&frame, "snapshot, Some(id)");
    assert_diff_background(&frame, x, y, "diff.deleted.word");
}

#[test]
fn project_diff_keeps_both_sides_of_an_indentation_only_change_accessible() {
    let (mut workbench, mut state) = open_project_diff_for(&["example.rs"]);
    state.styles = diff_styles();
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "    first();\n\t  read(id);\n",
        "first();\n      read(id);\n",
    );
    let split = project_frame_with_deletion(&mut workbench, &state, "read(id)");
    let (x, y) = hit(&split, "read(id)");
    let row = &split.rows[usize::from(y)];
    let text: String = row.spans.iter().map(|span| span.text.as_str()).collect();
    let right = u16::try_from(text[..text.rfind("read(id)").unwrap()].width()).unwrap();
    assert!(right > x);
    for column in 3..=6 {
        assert_diff_background(&split, x - column, y, "diff.deleted.word");
        assert_diff_background(&split, right - column, y, "diff.added.word");
    }
    for (column, role) in [
        (x - 2, "diff.deleted"),
        (x - 1, "diff.deleted"),
        (right - 2, "diff.added"),
        (right - 1, "diff.added"),
    ] {
        assert_diff_background(&split, column, y, role);
    }
    command(&mut workbench, &state, "git.diff.layout.toggle");
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    let frame = workbench.render(&state, 100, 12).unwrap();
    let (x, y) = hit(&frame, "read(id)");
    for (kind, column) in [
        (MouseKind::Press, x),
        (MouseKind::Drag, x + 3),
        (MouseKind::Release, x + 3),
    ] {
        workbench
            .mouse(
                &MouseEvent {
                    kind,
                    column,
                    row: y + 1,
                },
                &state,
                frame.width,
                frame.height,
            )
            .unwrap();
    }
    command(&mut workbench, &state, "focus-left");
    let frame = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(frame.cursor, Some((x + 3, y)));
    assert_eq!(hit(&frame, "read(id)"), (x, y));
    assert_diff_gutter(&frame, x - 6, y, "diff.deleted");
    assert_diff_gutter(&frame, x - 6, y + 1, "diff.added");
    command(&mut workbench, &state, "focus-right");
    let frame = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(frame.cursor, Some((x + 3, y + 1)));
    let effects = command(&mut workbench, &state, "yank-to-clipboard");
    assert!(effects.iter().any(|effect| matches!(effect,
        Effect::ClipboardWrite { primary: false, text } if text == "read"
    )));

    mouse(&mut workbench, &state, &frame, MouseKind::Press, "read(id)");
    mouse(&mut workbench, &state, &frame, MouseKind::Drag, "d(id)");
    mouse(&mut workbench, &state, &frame, MouseKind::Release, "d(id)");
    let effects = command(&mut workbench, &state, "yank-to-clipboard");
    assert!(effects.iter().any(|effect| matches!(effect,
        Effect::ClipboardWrite { primary: false, text } if text == "read"
    )));
}

#[test]
fn aligning_a_shifted_block_does_not_move_the_cursor_inside_shared_indentation() {
    let (mut workbench, mut state) = open_project_diff_for(&["example.rs"]);
    state.styles = diff_styles();
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "    first();\n        nested();\n",
        "first();\n    nested();\n",
    );
    command(&mut workbench, &state, "git.diff.layout.unified");
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    let frame = project_frame_with_deletion(&mut workbench, &state, "nested()");
    let (x, y) = hit(&frame, "nested()");
    let column = x - 8 + 1;
    assert_diff_background(&frame, column, y, "diff.deleted.word");
    for kind in [MouseKind::Press, MouseKind::Release] {
        workbench
            .mouse(
                &MouseEvent {
                    kind,
                    column,
                    row: y + 1,
                },
                &state,
                frame.width,
                frame.height,
            )
            .unwrap();
    }
    command(&mut workbench, &state, "focus-left");
    assert_eq!(
        workbench.render(&state, 100, 12).unwrap().cursor,
        Some((column, y))
    );
    command(&mut workbench, &state, "focus-right");
    assert_eq!(
        workbench.render(&state, 100, 12).unwrap().cursor,
        Some((column, y + 1))
    );
}

#[test]
fn project_diff_keeps_hunk_background_and_highlights_extra_indentation() {
    let (mut workbench, mut state) = open_project_diff_for(&["example.rs"]);
    state.styles = diff_styles();
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "context\n                first();\n        second();\n",
        "context\n        first();\n                second();\n",
    );
    command(&mut workbench, &state, "git.diff.layout.unified");
    let frame = project_frame_with_deletion(&mut workbench, &state, "first()");
    let (x, y) = hit(&frame, "first()");
    let start = x - 16;
    for (row, indent, role, code) in [
        (y, 16, "diff.deleted", "first()"),
        (y + 1, 8, "diff.added", "first()"),
        (y + 2, 8, "diff.deleted", "second()"),
        (y + 3, 16, "diff.added", "second()"),
    ] {
        assert_diff_gutter(&frame, start, row, role);
        let text: String = frame.rows[usize::from(row)]
            .spans
            .iter()
            .map(|span| span.text.as_str())
            .collect();
        let code_start = u16::try_from(text[..text.find(code).unwrap()].width()).unwrap();
        for offset in 0..indent {
            assert_diff_background(
                &frame,
                code_start - indent + offset,
                row,
                if indent > 8 && offset >= 8 {
                    if role == "diff.deleted" {
                        "diff.deleted.word"
                    } else {
                        "diff.added.word"
                    }
                } else {
                    role
                },
            );
        }
        assert_diff_background(&frame, start + indent, row, role);
        assert_diff_background(&frame, start + indent + 5, row, role);
    }
}

#[test]
fn project_diff_highlights_only_inserted_words_on_a_replaced_line() {
    let (mut workbench, mut state) = open_project_diff_for(&["example.rs"]);
    state.styles = diff_styles();
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "column: Ident,\n",
        "column: &'a Ident,\n",
    );
    command(&mut workbench, &state, "git.diff.layout.unified");
    let frame = project_frame_with_deletion(&mut workbench, &state, "column: Ident,");
    assert_solid_diff_line(&frame, "column: Ident,", frame.width, "diff.deleted");
    let (old, deleted) = hit(&frame, "column: Ident,");
    let (x, y) = hit(&frame, "&'a");
    for (column, row, role) in [
        (old + 1, deleted, "diff.deleted.shared"),
        (x + 4, y, "diff.added.shared"),
    ] {
        let span = span_at(&frame, column, row);
        assert_eq!(span.base_style.as_deref().unwrap_or(&span.style), role);
    }
    for column in x..x + 3 {
        assert_diff_background(&frame, column, y, "diff.added.word");
    }
    for column in [x - 1, x + 3, x + 4, frame.width - 1] {
        assert_diff_background(&frame, column, y, "diff.added");
    }
}

#[test]
fn project_diff_keeps_deleted_function_lines_uniform_after_a_rewritten_header() {
    let (mut workbench, mut state) = open_project_diff_for(&["example.rs"]);
    state.styles = diff_styles();
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "impl<'a> ScalarField<'a> {\n    fn get(&'a self) -> &'a Ident {\n        &self.column\n    }\n\n",
        "impl ScalarField<'_> {\n",
    );
    command(&mut workbench, &state, "git.diff.layout.unified");
    let frame = project_frame_with_deletion(&mut workbench, &state, "impl<'a>");
    let (x, y) = hit(&frame, "impl<'a>");
    assert_diff_background(&frame, x + 4, y, "diff.deleted.word");
    let (x, y) = hit(&frame, "'_>");
    assert_diff_background(&frame, x + 1, y, "diff.added.word");
    let (x, y) = hit(&frame, "    fn get");
    for row in y..y + 4 {
        for column in x..frame.width {
            assert_diff_background(&frame, column, row, "diff.deleted");
        }
    }
}

#[test]
fn project_diff_highlights_words_after_a_tab_and_a_wide_character() {
    let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "\t界 old end\n",
        "\t界 new end\n",
    );
    let frame = project_frame_with_deletion(&mut workbench, &state, "界 old end");
    for (word, role) in [("old", "diff.deleted.word"), ("new", "diff.added.word")] {
        let (x, y) = hit(&frame, word);
        let span = span_at(&frame, x, y);
        assert_eq!(span.text, word);
        assert_eq!(span.style, role);
        assert_ne!(span_at(&frame, x - 1, y).style, role);
        assert_ne!(span_at(&frame, x + 3, y).style, role);
    }
}

#[test]
fn raw_diff_starts_at_the_hunk_when_patch_headers_do_not_fit() {
    for (lines, height, first_visible) in [
        (2, 18, "diff --git a/note.txt b/note.txt"),
        (40, 8, "@@ -0,0 +1,40 @@"),
    ] {
        let (mut workbench, state) = browser();
        let mut raw = format!(
            "diff --git a/note.txt b/note.txt\nindex 1111111..2222222 100644\n--- a/note.txt\n+++ b/note.txt\n@@ -0,0 +1,{lines} @@\n"
        );
        raw.extend((0..lines).map(|line| format!("+line {line}\n")));
        publish(
            &mut workbench,
            &state,
            PreviewContent::Diff { text: raw },
            true,
        );
        let frame = workbench.render(&state, 100, height).unwrap();
        let (_, header) = hit(&frame, "Unstaged");
        assert_eq!(hit(&frame, first_visible).1, header + 1);
        assert!(selected(&frame).iter().any(|row| row == "+line 0"));
    }
}

#[test]
fn a_binary_diff_has_no_text_selection_or_source_jump() {
    let (mut workbench, state) = browser();
    publish(
        &mut workbench,
        &state,
        PreviewContent::Diff {
            text: "diff --git a/f b/f\nBinary files a/f and b/f differ\n".into(),
        },
        true,
    );
    for name in [
        "diff.range-selection",
        "diff.move-next",
        "diff.move-previous",
        "diff.goto-first",
        "diff.goto-last",
    ] {
        command(&mut workbench, &state, name);
    }
    let frame = workbench.render(&state, 100, 18).unwrap();
    hit(&frame, "Binary files a/f and b/f differ");
    assert!(frame.cursor.is_none());
    assert!(selected(&frame).is_empty());
    workbench.pages.take_requests();
    let effects = command(&mut workbench, &state, "diff.edit-source");
    assert!(matches!(
        effects.as_slice(),
        [Effect::Error(error)] if error.message == "this diff has no selected source line"
    ));
    assert!(workbench.pages.take_requests().is_empty());
}

#[test]
fn split_patch_colors_only_the_gaps_between_changes_in_the_same_block() {
    let (mut workbench, mut state) = browser();
    state.styles = diff_styles();
    let raw = "diff --git a/note.txt b/note.txt\n--- a/note.txt\n+++ b/note.txt\n@@ -1,5 +1,2 @@\n-first(old)\n-aaaa\n-bbbb\n-last(old)\n-cccc\n+first(new)\n+last(new)\n";
    publish(
        &mut workbench,
        &state,
        git_diff(vec![file("note.txt", raw)]),
        true,
    );
    let frame = workbench.render(&state, 160, 16).unwrap();
    let (x, first) = hit(&frame, "first(new)");
    assert_diff_background(&frame, x, first + 1, "diff.added");
    assert_diff_background(&frame, x - 1, first + 1, "diff.added");
    assert_diff_background(&frame, x, first + 4, "diff.filler");
}

#[test]
fn split_patch_fills_only_the_missing_side_of_an_added_blank_line() {
    let (mut workbench, state) = browser();
    let mut catalog = BindingCatalog::default();
    catalog
        .status
        .view_options
        .insert("diff".into(), json!({"filler-char": "╱"}));
    workbench.set_catalog(catalog);
    let raw = "diff --git a/note.txt b/note.txt\n--- a/note.txt\n+++ b/note.txt\n@@ -1 +1,2 @@\n context\n+\n";
    publish(
        &mut workbench,
        &state,
        git_diff(vec![file("note.txt", raw)]),
        true,
    );
    let frame = workbench.render(&state, 160, 16).unwrap();
    let (_, y) = hit(&frame, "context");
    let row = fixtures::row_text(&frame.rows[usize::from(y + 1)]);
    let (_, panes) = row.split_once('│').unwrap();
    let (left, right) = panes.split_once('│').unwrap();
    assert!(!left.is_empty());
    assert_eq!(left, "╱".repeat(left.width()));
    assert!(right.contains('2'));
    assert!(!right.contains('╱'));
}

#[test]
fn a_snapshot_with_a_recreated_path_refreshes_other_open_comparisons() {
    use zess_git::{TrackedChange, WorktreeEntryStatus};

    let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(&mut workbench, &state, &read, 7, "old\n", "new\n");
    let mut snapshot = git_worktree_snapshot(
        &state,
        &["alpha.txt", "z.txt", "z.txt"],
        &[],
        &["alpha.txt"],
    );
    snapshot.entries[1].status = WorktreeEntryStatus::Tracked {
        index: TrackedChange::Deleted,
        worktree: TrackedChange::Unmodified,
    };
    snapshot.entries[2].status = WorktreeEntryStatus::Untracked;
    let generation = sidebar_generation(&workbench);
    publish_project_sidebar(&mut workbench, &state, read.0, generation, snapshot, &[]);
    assert!(
        comparison_reads(&workbench)
            .iter()
            .any(|read| read.3.path == "alpha.txt")
    );
}
