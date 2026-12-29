use super::*;

#[test]
fn an_open_fold_does_not_expand_across_a_hunk_removed_from_the_comparison() {
    let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let baseline = numbered_lines("line", 1..=65);
    let index = baseline.replace("line 32", "middle");
    let current = index.replace("line 01", "start").replace("line 65", "end");
    publish_project_file(&mut workbench, &state, &read, 7, &baseline, &current);
    let before = project_frame_with_deletion_at_height(&mut workbench, &state, "line 32", 70);
    mouse(&mut workbench, &state, &before, MouseKind::Press, "+");
    let opened = workbench.render(&state, 100, 70).unwrap();
    hit(&opened, "line 12");
    mouse(&mut workbench, &state, &opened, MouseKind::Press, "end");

    let lines = workbench.publish_git_worktree(
        &state.workspace_root,
        7,
        "note.txt",
        &index_snapshot("note.txt", "updated", &index),
    );
    lines.set_changes(
        workbench.documents.text(7).unwrap(),
        zess_git::compare_lines(&index, &current),
    );
    workbench.poll_git_comparison();
    let frame = workbench.render(&state, 100, 70).unwrap();
    hit(&frame, "start");
    hit(&frame, "end");
    assert!(!frame.rows.iter().any(|row| {
        let text = fixtures::row_text(row);
        text.contains("middle") || text.contains("line 48")
    }));
}

#[test]
fn a_clean_live_document_stays_folded_until_its_cursor_is_edited() {
    let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let baseline = numbered_lines("line", 1..=65);
    let current = baseline.replace("line 32", "middle");
    publish_project_file(&mut workbench, &state, &read, 7, &baseline, &current);
    let before = project_frame_with_deletion(&mut workbench, &state, "line 32");
    mouse(&mut workbench, &state, &before, MouseKind::Press, "middle");
    let lines = workbench.publish_git_worktree(
        &state.workspace_root,
        7,
        "note.txt",
        &index_snapshot("note.txt", "updated", &current),
    );
    lines.set_changes(workbench.documents.text(7).unwrap(), Vec::new());
    workbench.poll_git_comparison();
    let clean = workbench.render(&state, 100, 70).unwrap();
    assert_eq!(
        clean.cursor.unwrap().1,
        assert_fold_marker(&workbench, &clean)
    );
    assert!(workbench.git_cursor_hunk(&state).is_none());

    modal_diff_bindings(&mut workbench);
    workbench.key("i", &state, 100).unwrap();
    let editing = workbench.render(&state, 100, 70).unwrap();
    assert_eq!(editing.cursor.unwrap().1, hit(&editing, "middle").1);
    assert!(
        !editing
            .rows
            .iter()
            .any(|row| fixtures::row_text(row).contains("line 48"))
    );
    workbench.key("#", &state, 100).unwrap();
    assert_eq!(
        workbench.documents.text(7).unwrap().text(),
        current.replace("middle", "#middle")
    );
}

#[test]
fn counted_vertical_motions_cross_project_diff_folds_without_expanding_them() {
    let (mut workbench, state) = show_folded_project_diff();
    let previous = workbench.render(&state, 100, 12).unwrap();
    assert_fold_marker(&workbench, &previous);
    let pane = workbench.active_pane().unwrap();

    workbench.key("l", &state, 100).unwrap();
    command(&mut workbench, &state, "count-4");
    workbench.key("j", &state, 100).unwrap();
    assert_eq!(
        workbench.documents.position(pane.buffer_id, pane.view_id),
        Some((4, 1))
    );

    command(&mut workbench, &state, "count-2");
    workbench.key("j", &state, 100).unwrap();
    assert_eq!(
        workbench.documents.position(pane.buffer_id, pane.view_id),
        Some((18, 1))
    );
    let frame = workbench.render(&state, 100, 12).unwrap();
    assert_fold_marker(&workbench, &frame);

    workbench.key("v", &state, 100).unwrap();
    command(&mut workbench, &state, "count-2");
    workbench.key("Up", &state, 100).unwrap();
    assert_eq!(
        workbench.documents.position(pane.buffer_id, pane.view_id),
        Some((4, 1))
    );
    let frame = workbench.render(&state, 100, 12).unwrap();
    assert_fold_marker(&workbench, &frame);
    let effects = command(&mut workbench, &state, "yank-to-clipboard");
    assert!(effects.iter().any(|effect| matches!(effect,
        Effect::ClipboardWrite {primary: false, text} if text == "ontext 03\ncontext 16\nco"
    )));
}

#[test]
fn words_and_search_follow_visible_project_ranges_until_the_fold_opens() {
    let (mut workbench, state) = show_folded_project_diff();
    let pane = workbench.active_pane().unwrap();
    command(&mut workbench, &state, "count-4");
    command(&mut workbench, &state, "move-down");
    command(&mut workbench, &state, "goto-line-end");
    command(&mut workbench, &state, "count-2");
    command(&mut workbench, &state, "move-word-end-forward");
    assert_eq!(
        workbench
            .documents
            .position(pane.buffer_id, pane.view_id)
            .unwrap()
            .0,
        17
    );
    let effects = command(&mut workbench, &state, "yank-to-clipboard");
    assert!(effects.iter().any(|effect| matches!(effect,
        Effect::ClipboardWrite { primary: false, text } if text == "context"
    )));
    workbench
        .documents
        .registers()
        .set_search_pattern("context (08|18)".into());
    command(&mut workbench, &state, "search-next");
    assert_eq!(
        workbench
            .documents
            .position(pane.buffer_id, pane.view_id)
            .unwrap()
            .0,
        19
    );
    let folded = workbench.render(&state, 100, 12).unwrap();
    assert_fold_marker(&workbench, &folded);
    for key in ["z", "R"] {
        workbench.key(key, &state, 100).unwrap();
    }
    command(&mut workbench, &state, "search-previous");
    assert_eq!(
        workbench
            .documents
            .position(pane.buffer_id, pane.view_id)
            .unwrap()
            .0,
        9
    );
}

#[test]
fn clicking_a_project_diff_fold_reveals_the_unchanged_source_lines() {
    let (mut workbench, state) = show_folded_project_diff();
    command(&mut workbench, &state, "git.diff.layout.unified");
    let folded = workbench.render(&state, 100, 12).unwrap();
    hit(&folded, "context 03");
    hit(&folded, "context 16");
    assert_fold_marker(&workbench, &folded);
    assert!(
        !folded
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .any(|span| span.text.contains("context 04"))
    );

    workbench
        .command(
            zess_plugin::CommandInvocation {
                name: "git.diff.layout.toggle".into(),
                argument: None,
            },
            &state,
            &mut Vec::new(),
        )
        .unwrap();
    let split = workbench.render(&state, 100, 12).unwrap();
    let row = assert_fold_marker(&workbench, &split);
    workbench
        .mouse(
            &MouseEvent {
                kind: MouseKind::Press,
                column: split.width - 1,
                row,
            },
            &state,
            split.width,
            split.height,
        )
        .unwrap();
    let split = workbench.render(&state, 100, 12).unwrap();
    mouse(&mut workbench, &state, &split, MouseKind::Press, "+");
    let expanded = workbench.render(&state, 100, 12).unwrap();
    hit(&expanded, "context 04");
    let (column, _) = hit(&expanded, "context 05");
    let split_column = hit(&expanded, "new opening").0;
    assert!(column < split_column);
    assert!(
        !expanded
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .any(|span| span.text == "+" && span.style == "linenr")
    );

    mouse(
        &mut workbench,
        &state,
        &expanded,
        MouseKind::Press,
        "context 05",
    );
    let (baseline, _) = workbench.active_git_baseline().unwrap();
    assert!(baseline.readonly());
    assert_eq!(
        baseline.selections(crate::pages::live_diff::BASELINE_VIEW)[0].row,
        5
    );
}

#[test]
fn a_project_diff_fold_remains_clickable_when_the_gutter_has_no_line_numbers() {
    let (mut workbench, state) = show_folded_project_diff();
    let narrow = workbench.render(&state, 4, 64).unwrap();
    assert_fold_marker(&workbench, &narrow);
    mouse(&mut workbench, &state, &narrow, MouseKind::Press, "+");

    let expanded = workbench.render(&state, 100, 12).unwrap();
    hit(&expanded, "context 04");
}

#[test]
fn project_diff_fold_keys_act_on_the_focused_fold_and_preserve_its_source_position() {
    let (mut workbench, state) = open_project_diff_for(&["review.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let first = numbered_lines("first", 1..=18);
    let second = numbered_lines("second", 1..=18);
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        &format!("old opening\n{first}old middle\n{second}old closing"),
        &format!("new opening\n{first}new middle\n{second}new closing"),
    );
    project_frame_with_deletion(&mut workbench, &state, "old opening");
    command(&mut workbench, &state, "focus-right");
    let pane = workbench.active_pane().unwrap();

    for key in ["z", "j", "z", "j"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let frame = workbench.render(&state, 100, 48).unwrap();
    assert_eq!(frame.cursor.unwrap().1, hit(&frame, "second 03").1 + 1);
    for key in ["z", "o", "j", "l"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let expanded = workbench.render(&state, 100, 48).unwrap();
    hit(&expanded, "second 04");
    assert_eq!(
        assert_fold_marker(&workbench, &expanded),
        hit(&expanded, "first 03").1 + 1
    );
    let source_position = workbench.documents.position(pane.buffer_id, pane.view_id);

    for key in ["z", "c"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let closed = workbench.render(&state, 100, 48).unwrap();
    assert_eq!(closed.cursor.unwrap().1, hit(&closed, "second 03").1 + 1);
    assert_eq!(
        workbench.documents.position(pane.buffer_id, pane.view_id),
        source_position
    );
    for key in ["z", "a", "z", "k", "z", "a"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let opened = workbench.render(&state, 100, 48).unwrap();
    hit(&opened, "first 04");
    hit(&opened, "second 04");
}

#[test]
fn project_diff_fold_all_keys_apply_to_files_loaded_after_the_command() {
    let (mut workbench, state) = open_project_diff_for(&["first.txt", "second.txt", "third.txt"]);
    let [first] = comparison_reads(&workbench).try_into().unwrap();
    let context = numbered_lines("context", 1..=18);
    publish_project_file(
        &mut workbench,
        &state,
        &first,
        7,
        &format!("first old\n{context}first old end"),
        &format!("first new\n{context}first new end"),
    );
    project_frame_with_deletion(&mut workbench, &state, "first old");
    workbench.render(&state, 100, 48).unwrap();
    let [second, third] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(second.3.path, "second.txt");
    command(&mut workbench, &state, "focus-right");
    for key in ["z", "R"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let later = numbered_lines("later", 1..=18);
    publish_project_file(
        &mut workbench,
        &state,
        &second,
        8,
        &format!("second old\n{later}second old end"),
        &format!("second new\n{later}second new end"),
    );
    let opened = project_frame_with_deletion_at_height(&mut workbench, &state, "second old", 60);
    hit(&opened, "context 04");
    hit(&opened, "later 04");

    for key in ["z", "M"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert!(comparison_reads(&workbench).is_empty());
    assert_eq!(third.3.path, "third.txt");
    publish_project_file(
        &mut workbench,
        &state,
        &third,
        9,
        &format!("third old\n{context}third old end"),
        &format!("third new\n{context}third new end"),
    );
    let closed = project_frame_with_deletion_at_height(&mut workbench, &state, "third old", 48);
    assert_eq!(
        closed
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .filter(|span| span.text == "+" && span.style == "linenr")
            .count(),
        3,
    );
}
