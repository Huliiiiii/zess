use super::*;

#[test]
fn reconnecting_project_diff_refreshes_the_active_file_before_pending_prefetches() {
    let state = SessionSnapshot::default();
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    publish_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        DiffSide::Staged,
        &["alpha.txt", "beta.txt"],
    );
    command(&mut workbench, &state, "git.diff.layout.unified");
    let alpha = request_explicit_index(&mut workbench, &state);
    show_project_file(
        &mut workbench,
        &state,
        &alpha,
        7,
        "alpha base\n",
        "alpha staged\n",
    );
    let [prefetch] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(prefetch.3.path, "beta.txt");

    workbench.reconnect_git_sidebar();
    let [reconnected] = comparison_reads(&workbench).try_into().unwrap();
    assert_ne!(reconnected.0, subscription);
    assert_eq!(reconnected.2, DiffSide::Staged);
    assert_eq!(reconnected.3, alpha.3);

    publish_comparison(
        &mut workbench,
        &state,
        &prefetch,
        8,
        GitComparison::Unstaged {
            target: prefetch.3.clone(),
            baseline: index_snapshot("beta.txt", &"a".repeat(40), "beta base\n"),
        },
    );
    let frame = workbench.render(&state, 100, 12).unwrap();
    hit(&frame, "alpha.txt");
    assert!(
        !frame
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .any(|span| { span.text.contains("alpha base") || span.text.contains("alpha staged") })
    );
    assert!(workbench.documents.text(7).is_none());
    assert!(workbench.documents.requests().is_empty());

    show_project_file(
        &mut workbench,
        &state,
        &reconnected,
        9,
        "fresh alpha base\n",
        "fresh alpha staged\n",
    );
    let frame = workbench.render(&state, 100, 12).unwrap();
    assert!(hit(&frame, "fresh alpha base").1 < hit(&frame, "fresh alpha staged").1);
    assert_eq!(project_pane(&workbench).buffer_id, 9);
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:alpha.txt")
    );
}

#[test]
fn project_diff_prefetches_past_cached_files_in_scroll_order() {
    let (mut workbench, mut state) =
        open_project_diff_for(&["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"]);
    state.editor_options.scroll_lines = 4;
    workbench.set_terminal_focused(false);
    comparison_reads(&workbench);
    command(&mut workbench, &state, "data.move-down");
    let [above] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(above.3.path, "b.txt");
    command(&mut workbench, &state, "data.move-down");
    let [middle] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(middle.3.path, "c.txt");

    let additions = numbered_lines("added line", 0..13);
    publish_project_file(
        &mut workbench,
        &state,
        &middle,
        7,
        "middle old\n",
        &format!("middle current\n{additions}"),
    );
    let frame = project_frame_with_deletion(&mut workbench, &state, "middle old");
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::ScrollDown,
        "middle current",
    );
    command(&mut workbench, &state, "focus-right");
    let before = workbench.render(&state, 100, 12).unwrap();
    assert!(comparison_reads(&workbench).is_empty());

    workbench.set_terminal_focused(true);
    workbench.render(&state, 100, 12).unwrap();
    let [below] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(below.3.path, "d.txt");
    workbench.render(&state, 100, 12).unwrap();
    assert!(comparison_reads(&workbench).is_empty());

    publish_project_file(
        &mut workbench,
        &state,
        &below,
        8,
        "below old\n",
        "below current\n",
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let reads = loop {
        workbench.poll_git_comparison();
        workbench.render(&state, 100, 12).unwrap();
        let reads = comparison_reads(&workbench);
        if !reads.is_empty() {
            break reads;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "Expected another comparison request after loading d.txt"
        );
        std::thread::yield_now();
    };
    let [next] = reads.try_into().unwrap();
    assert_eq!(next.3.path, "e.txt");
    publish_comparison_outcome(
        &mut workbench,
        &state,
        &next,
        GitComparisonOutcome::Unavailable(GitComparisonUnavailable::Binary),
    );
    workbench.render(&state, 100, 12).unwrap();
    assert!(comparison_reads(&workbench).is_empty());
    publish_project_file(
        &mut workbench,
        &state,
        &above,
        9,
        "above old\n",
        "above current\n",
    );
    let after = workbench.render(&state, 100, 12).unwrap();

    assert!(comparison_reads(&workbench).is_empty());
    assert_eq!(hit(&after, "added line 05"), hit(&before, "added line 05"));
    assert_eq!(after.cursor, before.cursor);
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 7);
    assert!(!workbench.git_sidebar_focused());
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:c.txt")
    );
}

#[test]
fn refreshing_one_project_file_discards_only_its_stale_comparison() {
    let (mut workbench, state) = open_project_diff_for(&["a", "b"]);
    workbench.render(&state, 100, 12).unwrap();
    let [a, b] = comparison_reads(&workbench).try_into().unwrap();
    workbench.invalidate_git_sidebar_comparison(Some(&["a".into()]));
    workbench.render(&state, 100, 12).unwrap();
    let [replacement] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(replacement.3.path, "a");
    assert_ne!(a.4, replacement.4);

    publish_project_file(&mut workbench, &state, &b, 8, "old b\n", "new b\n");
    publish_comparison(
        &mut workbench,
        &state,
        &a,
        9,
        GitComparison::Unstaged {
            target: a.3.clone(),
            baseline: index_snapshot("a", "stale", "stale a\n"),
        },
    );
    assert!(workbench.documents.requests().is_empty());
    show_project_file(
        &mut workbench,
        &state,
        &replacement,
        7,
        "old a\n",
        "new a\n",
    );
    let frame = project_frame_with_deletion(&mut workbench, &state, "old b");
    hit(&frame, "old a");
    assert_eq!(project_pane(&workbench).buffer_id, 7);
}

#[test]
fn selecting_project_diff_files_keeps_pending_prefetches() {
    let state = SessionSnapshot::default();
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    publish_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        DiffSide::Unstaged,
        &["a.txt", "b.txt", "c.txt"],
    );
    let [first] = comparison_reads(&workbench).try_into().unwrap();
    let additions = "added line\n".repeat(14);
    publish_project_file(
        &mut workbench,
        &state,
        &first,
        7,
        "first old\n",
        &format!("first current\n{additions}"),
    );
    workbench.render(&state, 100, 12).unwrap();
    assert!(comparison_reads(&workbench).is_empty());
    project_frame_with_deletion(&mut workbench, &state, "first old");
    let [prefetch] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(prefetch.3.path, "b.txt");

    command(&mut workbench, &state, "data.move-down");
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:b.txt")
    );
    assert!(comparison_reads(&workbench).is_empty());
    command(&mut workbench, &state, "data.move-down");
    let [selected] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(selected.3.path, "c.txt");
    assert_ne!(selected.4, prefetch.4);

    show_project_file(
        &mut workbench,
        &state,
        &selected,
        9,
        "selected old\n",
        "selected current\n",
    );
    publish_project_file(
        &mut workbench,
        &state,
        &prefetch,
        8,
        "prefetched old\n",
        "prefetched current\n",
    );
    assert_eq!(project_pane(&workbench).buffer_id, 9);
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:c.txt")
    );
    command(&mut workbench, &state, "data.move-up");
    assert_eq!(project_pane(&workbench).buffer_id, 8);
    assert!(comparison_reads(&workbench).is_empty());
}

#[test]
fn sidebar_scroll_crosses_file_headers_without_changing_the_selected_file() {
    let (mut workbench, state) = open_two_file_project_diff();
    let before = workbench.render(&state, 100, 12).unwrap();
    let beta = hit(&before, "beta live").1;
    command(&mut workbench, &state, "data.count-3");
    command(&mut workbench, &state, "preview.move-down");
    let down = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&down, "beta live").1, beta - 3);
    assert!(workbench.git_sidebar_focused());
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:alpha.txt")
    );
    assert_eq!(project_pane(&workbench).buffer_id, 7);

    command(&mut workbench, &state, "preview.move-up");
    let up = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&up, "beta live").1, beta - 2);
}

#[test]
fn sidebar_scroll_moves_unwrapped_diff_columns_on_both_sides() {
    let (mut workbench, mut state) = open_project_diff_for(&["long.txt"]);
    state.text_options = serde_json::json!({"soft-wrap": false});
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let suffix = "x".repeat(100);
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        &format!("012old{suffix}"),
        &format!("012new{suffix}"),
    );
    let before = project_frame_with_deletion(&mut workbench, &state, "012old");
    let old = hit(&before, "012old");
    let new = hit(&before, "012new");
    command(&mut workbench, &state, "data.count-3");
    command(&mut workbench, &state, "preview.move-right");
    let right = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&right, "old"), old);
    assert_eq!(hit(&right, "new"), new);

    command(&mut workbench, &state, "preview.move-left");
    let left = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&left, "2old"), old);
    assert_eq!(hit(&left, "2new"), new);
    assert!(workbench.git_sidebar_focused());
}

#[test]
fn scrolling_down_keeps_loaded_rows_visible_until_the_next_diff_arrives() {
    let (mut workbench, mut state) = open_project_diff_for(&["alpha.txt", "beta.txt", "gamma.txt"]);
    state.editor_options.scroll_lines = 40;
    let [alpha] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &alpha,
        7,
        "original",
        numbered_lines("alpha", 0..30).trim_end(),
    );
    command(&mut workbench, &state, "git.diff.layout.unified");
    let frame = project_frame_with_deletion(&mut workbench, &state, "original");
    assert!(comparison_reads(&workbench).is_empty());
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::ScrollDown,
        "alpha 00",
    );
    let blocked = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&blocked, "alpha 29").1, 7);
    let [beta] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(beta.3.path, "beta.txt");
    mouse(
        &mut workbench,
        &state,
        &blocked,
        MouseKind::ScrollDown,
        "alpha 29",
    );
    let waiting = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&waiting, "alpha 29").1, 7);
    assert!(comparison_reads(&workbench).is_empty());

    publish_project_file(&mut workbench, &state, &beta, 8, "beta old", "beta new");
    let ready = project_frame_with_deletion(&mut workbench, &state, "beta old");
    assert_eq!(hit(&ready, "alpha 29").1, 7);
    assert_eq!(hit(&ready, "beta old").1, 9);
    state.editor_options.scroll_lines = 1;
    mouse(
        &mut workbench,
        &state,
        &ready,
        MouseKind::ScrollDown,
        "alpha 29",
    );
    let resumed = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&resumed, "beta new").1, 9);
}

#[test]
fn scrolling_up_prefetches_the_previous_diff_and_stops_at_the_loaded_header() {
    let (mut workbench, mut state) = open_project_diff_for(&["alpha.txt", "beta.txt"]);
    workbench.set_terminal_focused(false);
    comparison_reads(&workbench);
    command(&mut workbench, &state, "data.move-down");
    let [beta] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &beta,
        7,
        "beta old",
        &numbered_lines("beta", 0..30),
    );
    let frame = project_frame_with_deletion(&mut workbench, &state, "beta old");
    state.editor_options.scroll_lines = 8;
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::ScrollDown,
        "beta 00",
    );
    let down = workbench.render(&state, 100, 12).unwrap();
    assert!(comparison_reads(&workbench).is_empty());
    workbench.invalidate_git_sidebar_comparison(Some(&["alpha.txt".into()]));
    workbench.set_terminal_focused(true);
    state.editor_options.scroll_lines = 1;
    mouse(
        &mut workbench,
        &state,
        &down,
        MouseKind::ScrollUp,
        "beta 08",
    );
    let up = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&up, "beta 08").1, hit(&down, "beta 08").1 + 1);
    let [alpha] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(alpha.3.path, "alpha.txt");

    state.editor_options.scroll_lines = 20;
    mouse(&mut workbench, &state, &up, MouseKind::ScrollUp, "beta 08");
    let blocked = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&blocked, "beta old").1, 1);
    publish_comparison_outcome(
        &mut workbench,
        &state,
        &alpha,
        GitComparisonOutcome::Unavailable(GitComparisonUnavailable::Binary),
    );
    let ready = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&ready, "beta old").1, 1);
    mouse(
        &mut workbench,
        &state,
        &ready,
        MouseKind::ScrollUp,
        "beta old",
    );
    let resumed = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&resumed, "beta old").1, 3);
}

#[test]
fn scrolling_down_uses_the_visible_diff_while_a_refresh_is_pending() {
    let (mut workbench, mut state) = show_folded_project_diff();
    state.editor_options.scroll_lines = 1;
    workbench.invalidate_git_sidebar_comparison(None);
    workbench.refresh_open_git_project(&state);
    let [refresh] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(refresh.3.path, "review.txt");

    let before = workbench.render(&state, 100, 12).unwrap();
    mouse(
        &mut workbench,
        &state,
        &before,
        MouseKind::ScrollDown,
        "old opening",
    );
    let after = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(
        hit(&after, "old opening").1 + 1,
        hit(&before, "old opening").1
    );
}

#[test]
fn saving_a_restored_diff_includes_dirty_files_outside_the_prefetch_window() {
    let (mut workbench, mut state) = open_two_file_project_diff();
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    state.buffers[0].modified = true;
    let mut restored = restore_project(&workbench, &mut state, &["alpha.txt", "beta.txt"]);
    let [alpha] = comparison_reads(&restored).try_into().unwrap();
    publish_project_file(&mut restored, &state, &alpha, 7, "old", "alpha");
    restored
        .apply_document(
            DocumentEvent::Snapshot(DocumentSnapshot {
                buffer_id: 8,
                version: 2,
                modified: true,
                readonly: false,
                language: None,
                path: None,
                text: "unsaved beta".into(),
                history: zess_protocol::document::DocumentHistory::default(),
            }),
            &state,
        )
        .unwrap();
    assert!(comparison_reads(&restored).is_empty());
    assert!(
        restored
            .native("quit", Value::Null, &state, &mut Vec::new())
            .is_err()
    );
    command(&mut restored, &state, "write-quit");
    let [
        DocumentRequest::Save {
            buffer_id: 8,
            sequence,
            ..
        },
    ] = restored.documents.requests()[..]
    else {
        panic!("expected only the offscreen worktree document to be saved")
    };
    assert!(restored.active_git_project());
    restored
        .apply_document(
            DocumentEvent::Saved {
                buffer_id: 8,
                sequence,
                version: 2,
            },
            &state,
        )
        .unwrap();
    assert!(!restored.active_git_project());
}

#[test]
fn horizontal_sidebar_scroll_cancels_a_pending_hunk_jump_only_when_columns_move() {
    for (width, sidebar_focused, selected) in
        [(100, true, "file:alpha.txt"), (5, false, "file:beta.txt")]
    {
        let (mut workbench, mut state) = open_project_diff_for(&["alpha.txt", "beta.txt"]);
        state.text_options = serde_json::json!({"soft-wrap": false});
        let [first] = comparison_reads(&workbench).try_into().unwrap();
        show_project_file(
            &mut workbench,
            &state,
            &first,
            7,
            "old a",
            &"x".repeat(width),
        );
        command(&mut workbench, &state, HunkMotion::Last.id());
        let [next] = comparison_reads(&workbench).try_into().unwrap();
        assert!(workbench.git_sidebar_focused());

        command(&mut workbench, &state, "preview.move-right");
        show_project_file(&mut workbench, &state, &next, 8, "old b", "new b");
        assert_eq!(workbench.git_sidebar_focused(), sidebar_focused);
        assert_eq!(
            workbench.git.as_ref().unwrap().pages.primary_item(),
            Some(selected)
        );
    }
}

#[test]
fn unstaging_an_unstaged_hunk_cancels_a_jump_to_a_loading_file() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt", "beta.txt"]);
    let [first] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(&mut workbench, &state, &first, 7, "old a\n", "new a\n");
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    command(&mut workbench, &state, HunkMotion::Next.id());
    let [next] = comparison_reads(&workbench).try_into().unwrap();
    assert!(command(&mut workbench, &state, "git.diff.unstage-hunk").is_empty());
    show_project_file(&mut workbench, &state, &next, 8, "old b\n", "new b\n");
    assert_eq!(workbench.active_document(&state).unwrap().buffer_id, 7);
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:alpha.txt")
    );
}

#[test]
fn pasting_into_the_current_file_cancels_a_jump_to_a_loading_hunk() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt", "beta.txt"]);
    let [first] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(&mut workbench, &state, &first, 7, "old a\n", "new a\n");
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    command(&mut workbench, &state, HunkMotion::Next.id());
    let [next] = comparison_reads(&workbench).try_into().unwrap();
    workbench.paste("editing", &state).unwrap();
    show_project_file(&mut workbench, &state, &next, 8, "old b\n", "new b\n");
    assert_eq!(workbench.active_document(&state).unwrap().buffer_id, 7);
    assert!(
        workbench
            .documents
            .text(7)
            .unwrap()
            .text()
            .contains("editing")
    );
}

#[test]
fn removing_the_top_project_diff_file_keeps_the_active_file_cursor() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt", "beta.txt"]);
    let [alpha] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(
        &mut workbench,
        &state,
        &alpha,
        7,
        "alpha old\n",
        "alpha live\n",
    );
    workbench.render(&state, 100, 12).unwrap();
    let [beta] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &beta,
        8,
        "heading\nbeta old\nending\n",
        "heading\nbeta live\nending\n",
    );
    let before = project_frame_with_deletion(&mut workbench, &state, "beta old");
    command(&mut workbench, &state, "focus-right");
    mouse(
        &mut workbench,
        &state,
        &before,
        MouseKind::Press,
        "beta live",
    );
    let pane = workbench.active_pane().unwrap();
    assert_eq!(pane.buffer_id, 8);
    let position = workbench
        .documents
        .position(pane.buffer_id, pane.view_id)
        .unwrap();
    assert_eq!(position.0, 1);

    let subscription = workbench
        .git
        .as_ref()
        .unwrap()
        .pages
        .subscription()
        .unwrap();
    let generation = sidebar_generation(&workbench);
    publish_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        DiffSide::Unstaged,
        &["beta.txt"],
    );
    workbench.poll_git_comparison();
    let after = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(workbench.active_pane(), Some(pane));
    assert_eq!(
        workbench.documents.position(pane.buffer_id, pane.view_id),
        Some(position)
    );
    assert_eq!(hit(&after, "beta live").1, after.cursor.unwrap().1);
}

#[test]
fn review_quotes_wait_for_a_confirmed_comparison_after_a_failed_refresh() {
    let (mut workbench, state) = standalone_staged_comparison("index contents\n");
    workbench.focus_git_sidebar(false);
    project_frame_with_deletion(&mut workbench, &state, "before");
    let quote = workbench.selected_lines(&state).unwrap();
    assert_eq!(quote.code, "index contents\n");

    workbench.invalidate_git_sidebar_comparison(None);
    let [refresh] = comparison_reads(&workbench).try_into().unwrap();
    publish_comparison_outcome(
        &mut workbench,
        &state,
        &refresh,
        GitComparisonOutcome::Unavailable(GitComparisonUnavailable::Binary),
    );
    hit(
        &workbench.render(&state, 100, 12).unwrap(),
        "index contents",
    );
    assert!(workbench.selected_lines(&state).is_err());

    workbench.invalidate_git_sidebar_comparison(None);
    let [retry] = comparison_reads(&workbench).try_into().unwrap();
    publish_comparison(
        &mut workbench,
        &state,
        &retry,
        8,
        GitComparison::Staged {
            original_oid: "head".into(),
            staged_oid: "a".repeat(40),
            target: retry.3.clone(),
            baseline: "before\n".into(),
            patch_revision: None,
            hunks: Vec::new(),
        },
    );
    assert_eq!(workbench.selected_lines(&state).unwrap(), quote);
}

#[test]
fn refreshing_an_unrelated_file_does_not_accept_an_invalidated_comparison() {
    let (mut workbench, state) = standalone_staged_comparison("initial contents\n");
    workbench.invalidate_git_sidebar_comparison(None);
    let [refresh] = comparison_reads(&workbench).try_into().unwrap();
    workbench.invalidate_git_sidebar_comparison(Some(&["note.txt".into()]));
    workbench.invalidate_git_sidebar_comparison(Some(&["other.txt".into()]));

    publish_comparison(
        &mut workbench,
        &state,
        &refresh,
        9,
        GitComparison::Staged {
            original_oid: "head".into(),
            staged_oid: "a".repeat(40),
            target: refresh.3.clone(),
            baseline: "before\n".into(),
            patch_revision: None,
            hunks: Vec::new(),
        },
    );
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 8);
    let [replacement] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(replacement.3, refresh.3);
}

#[test]
fn unified_project_diff_half_page_scroll_lands_on_the_visible_source() {
    let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let baseline = format!("start\n{}end", numbered_lines("removed", 1..=10));
    publish_project_file(&mut workbench, &state, &read, 7, &baseline, "start\nend");
    command(&mut workbench, &state, "git.diff.layout.unified");
    project_frame_with_deletion(&mut workbench, &state, "removed 01");
    command(&mut workbench, &state, "focus-right");
    let pane = workbench.active_pane().unwrap();
    workbench.key("l", &state, 100).unwrap();

    command(&mut workbench, &state, "page-half-down");
    let (text, _) = workbench.active_git_baseline().unwrap();
    let height = workbench.editor_area(100, 12).height;
    assert_eq!(text.view(BASELINE_VIEW).cursor(), ((height - 1) / 2, 1));

    command(&mut workbench, &state, "page-half-up");
    assert!(workbench.active_git_baseline().is_none());
    assert_eq!(workbench.documents.position(7, pane.view_id), Some((0, 1)));
}

#[test]
fn project_diff_shows_an_unavailable_file_and_keeps_other_files_accessible() {
    let state = SessionSnapshot {
        styles: diff_styles(),
        editor_options: zess_plugin::EditorOptions {
            mouse: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    text_bindings(&mut workbench);
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    publish_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        DiffSide::Unstaged,
        &["alpha.txt", "binary.dat"],
    );
    let [alpha] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(
        &mut workbench,
        &state,
        &alpha,
        7,
        "alpha base\n",
        "alpha edited\n",
    );
    let [binary] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(binary.3.path, "binary.dat");

    let error = "Binary file";
    let effects = publish_comparison_outcome(
        &mut workbench,
        &state,
        &binary,
        GitComparisonOutcome::Unavailable(GitComparisonUnavailable::Binary),
    );
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::Notice(_)))
    );
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:alpha.txt")
    );
    let frame = workbench.render(&state, 100, 12).unwrap();
    let (column, row) = hit(&frame, error);
    assert_eq!(span_at(&frame, column, row).style, "error");
    assert!(
        span_at(&frame, column, row - 1)
            .text
            .starts_with("binary.dat")
    );

    mouse(&mut workbench, &state, &frame, MouseKind::Press, error);
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:binary.dat")
    );
    workbench.key("k", &state, 100).unwrap();
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:alpha.txt")
    );
    let frame = workbench.render(&state, 100, 12).unwrap();
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "alpha edited",
    );
    command(&mut workbench, &state, "diff.apply-selection");
    assert!(matches!(
        workbench.documents.requests().as_slice(),
        [DocumentRequest::Stage { buffer_id: 7, request, .. }] if request.changes == [zess_git::LineChange { original: 0..1, modified: 0..1 }]
    ));
}

#[test]
fn project_diff_shows_loading_for_each_buffer_until_its_first_snapshot() {
    use std::time::{Duration, Instant};

    let (mut workbench, state) = open_project_diff_for(&["alpha.txt", "beta.txt"]);
    let pane = project_pane(&workbench);
    let [alpha] = comparison_reads(&workbench).try_into().unwrap();
    let render = |workbench: &mut Workbench, at| {
        let mut frame = Frame {
            width: 80,
            height: 6,
            rows: vec![zess_ui::FrameRow::default(); 6],
            ..Default::default()
        };
        let area = PreviewArea {
            x: 0,
            y: 0,
            width: 80,
            height: 6,
        };
        workbench.statuslines.begin_frame(at);
        workbench.render_git_project(pane.view_id, &mut frame, area, true, &state);
        workbench.statuslines.finish_frame();
        frame
    };
    let indicators = |frame: &Frame| {
        frame
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| {
                row.spans
                    .iter()
                    .any(|span| span.style == "status" && span.text.trim() == "…")
            })
            .map(|(index, _)| index)
            .collect::<Vec<_>>()
    };
    let start_read = |workbench: &mut Workbench, request: &ComparisonRead, buffer_id| {
        let target = &request.3;
        publish_comparison(
            workbench,
            &state,
            request,
            buffer_id,
            GitComparison::Unstaged {
                target: target.clone(),
                baseline: index_snapshot(&target.path, &"a".repeat(40), "base\n"),
            },
        );
        assert_eq!(
            workbench.documents.requests(),
            [DocumentRequest::Read { buffer_id }]
        );
    };

    let later = Instant::now() + Duration::from_secs(1);
    let frame = render(&mut workbench, later);
    assert_eq!(hit(&frame, "alpha.txt").1, 0);
    assert!(indicators(&frame).is_empty());

    let before = Instant::now();
    start_read(&mut workbench, &alpha, 7);
    let after = Instant::now();
    assert!(indicators(&render(&mut workbench, before)).is_empty());
    let deadline = before
        + workbench
            .statuslines
            .loading_poll_timeout(before, Duration::from_secs(1));
    assert!(
        (before + Duration::from_millis(200)..=after + Duration::from_millis(200))
            .contains(&deadline)
    );
    assert!(workbench.statuslines.loading_due(deadline));
    assert_eq!(indicators(&render(&mut workbench, deadline)), [1]);

    command(&mut workbench, &state, "data.move-down");
    let [beta] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(beta.3.path, "beta.txt");
    let frame = render(&mut workbench, later);
    assert_eq!(hit(&frame, "beta.txt").1, 0);
    assert!(indicators(&frame).is_empty());
    start_read(&mut workbench, &beta, 8);
    command(&mut workbench, &state, "data.move-up");
    let later = Instant::now() + Duration::from_secs(1);
    assert_eq!(indicators(&render(&mut workbench, later)), [1, 3]);

    publish_project_snapshot(&mut workbench, &state, 8, beta.2, "beta live\n");
    let frame = render(&mut workbench, later);
    hit(&frame, "beta live");
    assert_eq!(indicators(&frame), [1]);

    publish_project_snapshot(&mut workbench, &state, 7, alpha.2, "alpha live\n");
    let frame = render(&mut workbench, later);
    hit(&frame, "alpha live");
    assert!(indicators(&frame).is_empty());
}

#[test]
fn project_diff_opens_the_worktree_at_the_focused_baseline_line() {
    let (mut workbench, state) = show_folded_project_diff();
    let frame = workbench.render(&state, 100, 12).unwrap();
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "old opening",
    );
    let source = workbench.active_pane().unwrap();
    command(&mut workbench, &state, "count-1");
    command(&mut workbench, &state, "count-7");
    command(&mut workbench, &state, "goto-file-start");
    let (baseline, _) = workbench.active_git_baseline().unwrap();
    assert_eq!(
        baseline
            .view(crate::pages::live_diff::BASELINE_VIEW)
            .cursor()
            .0,
        16
    );

    assert!(workbench.key("g", &state, 100).unwrap().is_empty());
    let effects = workbench.key("space", &state, 100).unwrap();
    assert!(matches!(
        effects.as_slice(),
        [Effect::DocumentJump { source: actual, action: CommandAction::OpenComparisonSource { path, line: 17, .. } }]
            if actual.pane == source && path == "review.txt"
    ));
    assert!(workbench.active_git_project());
}

#[test]
fn git_sidebar_uses_each_numeric_prefix_for_one_navigation_command() {
    let mut terminal = fixtures::Terminal::document("");
    terminal.bindings(&[
        ("data", "normal", &["j"], "data.move-down"),
        ("data", "normal", &["x"], "data.extend-lines"),
    ]);
    let (sidebar, generation) = open_git_sidebar(&mut terminal.workbench, &terminal.state);
    publish_sidebar(
        &mut terminal.workbench,
        &terminal.state,
        sidebar,
        generation,
        DiffSide::Unstaged,
        &["a", "b", "c", "d", "e", "f"],
    );

    for key in ["2", "j", "2", "x"] {
        terminal.key(key);
    }
    let pages = &terminal.workbench.git.as_ref().unwrap().pages;
    let selection = pages.git_sidebar_position().unwrap().selection;
    assert_eq!(selection.primary.as_deref(), Some("file:e"));
    assert_eq!(selection.selected, ["file:c", "file:d", "file:e"]);
}

fn git_filter_bindings(workbench: &mut Workbench) {
    let mut registry = Registry::<()>::default();
    registry.mode("git-sidebar", "filter");
    registry.register_action(
        "data.filter",
        "Filter items",
        zess_plugin::CommandScope::focused(&["filter-list"]),
        CommandImplementation::Native,
    );
    registry.binding("filter-list", "normal", &["/"], "data.filter");
    for (key, action) in [
        ("Esc", "prompt.cancel"),
        ("Enter", "prompt.submit"),
        ("Backspace", "prompt.delete-backward"),
    ] {
        registry.register_action(
            action,
            action,
            zess_plugin::CommandScope::focused(&["global"]),
            CommandImplementation::Native,
        );
        registry.binding("global", "prompt", &[key], action);
    }
    workbench.set_catalog(registry.binding_catalog());
}

#[test]
fn project_diff_follows_the_git_sidebar_filter_and_restores_the_file_on_cancel() {
    let (mut workbench, state) = open_project_diff_for(&[
        "aaa/alpha.txt",
        "aaa/b.txt",
        "aaa/c.txt",
        "client/src/beta.txt",
        "other/client/src/beta.txt",
    ]);
    git_filter_bindings(&mut workbench);
    let [initial] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(initial.3.path, "aaa/alpha.txt");

    workbench.render(&state, 100, 18).unwrap();
    workbench.pages.take_requests();
    workbench.key("/", &state, 100).unwrap();
    workbench.paste("./client/src", &state).unwrap();
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:client/src/beta.txt")
    );
    let [filtered] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(filtered.3.path, "client/src/beta.txt");
    show_project_file(
        &mut workbench,
        &state,
        &filtered,
        8,
        "old beta\n",
        "new beta\n",
    );
    publish_project_file(
        &mut workbench,
        &state,
        &initial,
        7,
        "old alpha\n",
        "new alpha\n",
    );
    let frame = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&frame, "client/src/beta.txt").1, 0);
    assert_eq!(project_pane(&workbench).buffer_id, 8);
    assert!(workbench.git_sidebar_focused());
    workbench.pages.take_requests();

    workbench.key("Esc", &state, 100).unwrap();
    assert!(!workbench.editor.prompt_active());
    let saved = workbench.git.as_ref().unwrap().pages.snapshot();
    assert_eq!(saved.stack.last().unwrap().mode, "normal");
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:aaa/alpha.txt")
    );
    assert_eq!(project_pane(&workbench).buffer_id, 7);
    assert!(workbench.pages.take_requests().is_empty());

    workbench.key("/", &state, 100).unwrap();
    workbench.paste("./client/src", &state).unwrap();
    workbench.key("Enter", &state, 100).unwrap();
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:client/src/beta.txt")
    );
    assert_eq!(project_pane(&workbench).buffer_id, 8);
    assert!(workbench.pages.take_requests().is_empty());
}

#[test]
fn project_diff_follows_the_first_filter_match_after_a_git_refresh() {
    let (mut workbench, state) = open_project_diff_for(&["a.txt"]);
    git_filter_bindings(&mut workbench);
    let [initial] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(&mut workbench, &state, &initial, 7, "old a\n", "new a\n");

    workbench.key("/", &state, 100).unwrap();
    workbench.paste(".rs", &state).unwrap();
    workbench.key("Enter", &state, 100).unwrap();
    let pages = &workbench.git.as_ref().unwrap().pages;
    assert_eq!(pages.primary_item(), None);
    let sidebar = pages.subscription().unwrap();
    let generation = sidebar_generation(&workbench);
    assert_eq!(project_pane(&workbench).buffer_id, 7);

    publish_sidebar(
        &mut workbench,
        &state,
        sidebar,
        generation,
        DiffSide::Unstaged,
        &["a.txt", "b.rs"],
    );
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:b.rs")
    );
    let [filtered] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(filtered.3.path, "b.rs");
    show_project_file(&mut workbench, &state, &filtered, 8, "old b\n", "new b\n");
    assert_eq!(project_pane(&workbench).buffer_id, 8);
}

#[test]
fn filtering_a_split_sidebar_leaves_the_original_diff_on_its_file() {
    let (mut workbench, state) = open_two_file_project_diff();
    git_filter_bindings(&mut workbench);
    let original = project_pane(&workbench);
    command(&mut workbench, &state, "hsplit");
    workbench.key("/", &state, 100).unwrap();
    workbench.paste("beta", &state).unwrap();
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:beta.txt")
    );
    assert_eq!(project_pane(&workbench), original);
    let sidebar = workbench
        .git
        .as_ref()
        .unwrap()
        .pages
        .subscription()
        .unwrap();
    let generation = sidebar_generation(&workbench);
    publish_sidebar(
        &mut workbench,
        &state,
        sidebar,
        generation,
        DiffSide::Unstaged,
        &["alpha.txt", "beta2.txt"],
    );
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:beta2.txt")
    );
    assert_eq!(project_pane(&workbench), original);
    assert!(comparison_reads(&workbench).is_empty());
}

#[test]
fn refreshing_the_same_filter_match_preserves_a_scrolled_project_diff() {
    let (mut workbench, state) = open_two_file_project_diff();
    git_filter_bindings(&mut workbench);
    workbench.key("/", &state, 100).unwrap();
    workbench.paste("alpha", &state).unwrap();
    workbench.key("Enter", &state, 100).unwrap();
    let frame = workbench.render(&state, 100, 10).unwrap();
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::ScrollDown,
        "alpha live",
    );
    assert!(workbench.git_sidebar_focused());
    assert_eq!(project_pane(&workbench).buffer_id, 8);
    let pages = &workbench.git.as_ref().unwrap().pages;
    assert_eq!(pages.primary_item(), Some("file:alpha.txt"));
    let sidebar = pages.subscription().unwrap();
    let generation = sidebar_generation(&workbench);

    publish_sidebar(
        &mut workbench,
        &state,
        sidebar,
        generation,
        DiffSide::Unstaged,
        &["alpha.txt", "beta.txt"],
    );
    assert_eq!(project_pane(&workbench).buffer_id, 8);
}

#[test]
fn cancelling_a_git_filter_restores_the_diff_when_the_previous_filter_had_no_matches() {
    let (mut workbench, state) = open_two_file_project_diff();
    git_filter_bindings(&mut workbench);
    workbench.key("/", &state, 100).unwrap();
    workbench.paste("betaz", &state).unwrap();
    workbench.key("Enter", &state, 100).unwrap();
    assert_eq!(workbench.git.as_ref().unwrap().pages.primary_item(), None);
    assert_eq!(project_pane(&workbench).buffer_id, 7);

    workbench.key("/", &state, 100).unwrap();
    workbench.key("Backspace", &state, 100).unwrap();
    assert_eq!(project_pane(&workbench).buffer_id, 8);
    workbench.key("Esc", &state, 100).unwrap();
    assert_eq!(workbench.git.as_ref().unwrap().pages.primary_item(), None);
    assert_eq!(project_pane(&workbench).buffer_id, 7);
}

#[test]
fn cancelling_a_git_filter_restores_the_diff_behind_a_selected_directory() {
    let (mut workbench, state) = project_diff_with_collapsed_sidebar_directory();
    git_filter_bindings(&mut workbench);
    command(&mut workbench, &state, "data.move-up");
    command(&mut workbench, &state, "data.move-up");
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("directory:a")
    );
    workbench.key("/", &state, 100).unwrap();
    workbench.paste("beta", &state).unwrap();
    assert_eq!(project_pane(&workbench).buffer_id, 8);
    workbench.key("Esc", &state, 100).unwrap();
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("directory:a")
    );
    assert_eq!(project_pane(&workbench).buffer_id, 7);
}

#[test]
fn filtering_the_git_sidebar_keeps_matching_selections_and_shows_the_new_primary() {
    let state = SessionSnapshot::default();
    let mut workbench = Workbench::default();
    let (sidebar, generation) = open_git_sidebar(&mut workbench, &state);
    let files = [
        "a.rs", "b.rs", "c.rs", "d.rs", "e.rs", "f.rs", "g.rs", "h.rs", "z.txt",
    ];
    publish_sidebar(
        &mut workbench,
        &state,
        sidebar,
        generation,
        DiffSide::Unstaged,
        &files,
    );
    workbench.render(&state, 100, 6).unwrap();
    command(&mut workbench, &state, "data.goto-last");
    command(&mut workbench, &state, "data.select-all");
    let pages = &mut workbench.git.as_mut().unwrap().pages;
    let before = pages.git_sidebar_position().unwrap();
    assert_eq!(before.selection.primary.as_deref(), Some("file:z.txt"));
    assert!(before.scroll > 0);

    pages.filter(Some(&PageFilter {
        kind: FilterKind::Plain,
        text: ".rs".into(),
    }));

    let selection = pages.git_sidebar_position().unwrap().selection;
    assert_eq!(selection.primary.as_deref(), Some("file:a.rs"));
    assert_eq!(
        selection.selected,
        files[..8]
            .iter()
            .map(|path| format!("file:{path}"))
            .collect::<Vec<_>>()
    );
    let frame = workbench.render(&state, 100, 6).unwrap();
    assert_eq!(hit(&frame, "M a.rs").1, 0);
}

#[test]
fn project_diff_reveals_a_collapsed_sidebar_file_when_scrolling_into_it() {
    let (mut workbench, state) = project_diff_with_collapsed_sidebar_directory();
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 7);
    workbench.activate_git_project();
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("directory:z")
    );
    workbench.pages.take_requests();

    command(&mut workbench, &state, "focus-right");
    let frame = workbench.render(&state, 100, 12).unwrap();
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::ScrollDown,
        "alpha live",
    );
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 8);
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:z/beta.txt"),
    );
    assert!(workbench.pages.take_requests().into_iter().any(|message| matches!(
        message,
        ClientMessage::Resource {
            request: ResourceRequest::Update { input, event: ResourceEvent::Select { .. }, .. },
        } if input.selection.primary.as_deref() == Some("file:z/beta.txt")
    )));
}

#[test]
fn inserting_a_line_above_the_project_diff_viewport_keeps_its_source_anchor() {
    let (mut workbench, mut state) = show_folded_project_diff();
    command(&mut workbench, &state, "git.diff.layout.unified");
    state.editor_options.scroll_lines = 6;
    let pane = workbench.active_pane().unwrap();
    let before = workbench.render(&state, 100, 12).unwrap();
    mouse(
        &mut workbench,
        &state,
        &before,
        MouseKind::ScrollDown,
        "old opening",
    );
    let scrolled = workbench.render(&state, 100, 12).unwrap();
    let anchor = hit(&scrolled, "context 03").1;
    assert_eq!(anchor, 0);
    assert!(scrolled.cursor.is_none());

    workbench
        .documents
        .edit(pane.buffer_id, pane.view_id, |text| {
            text.replace_line_range(pane.view_id, 1..2, "new line\ninserted line\n".into())
        })
        .unwrap();
    let waiting = workbench.render(&state, 100, 12).unwrap();
    assert!(waiting.cursor.is_none());
    assert_eq!(
        workbench
            .documents
            .position(pane.buffer_id, pane.view_id)
            .unwrap()
            .0,
        0
    );

    let updated = project_frame_with_deletion(&mut workbench, &state, "old closing");
    assert_eq!(hit(&updated, "context 03").1, anchor);
    assert!(updated.cursor.is_none());
    assert_fold_marker(&workbench, &updated);
}

#[test]
fn unified_project_diff_moves_through_removed_lines_and_preserves_the_target_column() {
    let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "first\nearlier\nsecond\nthird\nshared line\nx\nremoved line\nlast",
        "first\nsecond\nthird\nshared line\nadded line\nlast",
    );
    command(&mut workbench, &state, "git.diff.layout.unified");
    let frame = project_frame_with_deletion_at_height(&mut workbench, &state, "removed line", 18);
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "shared line",
    );
    let pane = workbench.active_pane().unwrap();
    for _ in 0..3 {
        workbench.key("l", &state, 100).unwrap();
    }
    assert_eq!(workbench.documents.position(7, pane.view_id), Some((3, 3)));
    for (key, baseline, position) in [
        ("j", true, (5, 1)),
        ("Down", true, (6, 3)),
        ("j", false, (4, 3)),
        ("k", true, (6, 3)),
        ("Up", true, (5, 1)),
        ("k", false, (3, 3)),
    ] {
        workbench.key(key, &state, 100).unwrap();
        let old = workbench.active_git_baseline();
        assert_eq!(old.is_some(), baseline, "{key} to {position:?}");
        let cursor = if let Some((text, _)) = old {
            text.view(BASELINE_VIEW).cursor()
        } else {
            workbench.documents.position(7, pane.view_id).unwrap()
        };
        assert_eq!(cursor, position);
    }
    command(&mut workbench, &state, "count-2");
    workbench.key("j", &state, 100).unwrap();
    let (text, _) = workbench.active_git_baseline().unwrap();
    assert_eq!(text.view(BASELINE_VIEW).cursor(), (6, 3));
    command(&mut workbench, &state, "git.diff.stage-hunk");
    assert!(matches!(
        workbench.documents.requests().as_slice(),
        [DocumentRequest::Stage { buffer_id: 7, request, .. }]
            if request.changes == [zess_git::LineChange { original: 5..7, modified: 4..5 }]
    ));
}

#[test]
fn unified_project_diff_moves_across_the_line_break_between_removed_and_added_text() {
    let (mut workbench, state) = show_folded_project_diff();
    command(&mut workbench, &state, "git.diff.layout.unified");
    let pane = workbench.active_pane().unwrap();
    workbench.key("h", &state, 100).unwrap();
    let (text, _) = workbench.active_git_baseline().unwrap();
    assert_eq!(text.view(BASELINE_VIEW).cursor(), (0, "old opening".len()));
    workbench.key("l", &state, 100).unwrap();
    assert!(workbench.active_git_baseline().is_none());
    assert_eq!(workbench.documents.position(7, pane.view_id), Some((0, 0)));
}

#[test]
fn opening_a_sidebar_file_centers_its_first_change_and_preserves_the_previous_viewport() {
    let (mut workbench, state) = open_project_diff_for(&["one.txt", "two.txt"]);
    let [one] = comparison_reads(&workbench).try_into().unwrap();
    let lines = numbered_lines("shared", 1..=30);
    publish_project_file(&mut workbench, &state, &one, 7, "first old", "first new");
    project_frame_with_deletion(&mut workbench, &state, "first old");
    let [two] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &two,
        8,
        &format!("{lines}second old\n{lines}"),
        &format!("{lines}second new\n{lines}"),
    );
    project_frame_with_deletion(&mut workbench, &state, "second old");
    command(&mut workbench, &state, "data.move-down");
    let preview = workbench.render(&state, 100, 12).unwrap();
    command(&mut workbench, &state, "git.sidebar.open");
    let entered = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(entered.cursor, Some(hit(&entered, "second new")));
    assert_eq!(hit(&entered, "second new").1, 4);
    command(&mut workbench, &state, "jump-backward");
    let restored = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&restored, "second old"), hit(&preview, "second old"));
}

#[test]
fn project_boundaries_and_search_follow_visible_rows_across_files() {
    let (mut workbench, state) = open_two_file_project_diff();
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    command(&mut workbench, &state, "goto-file-end");
    let pane = workbench.active_pane().unwrap();
    assert_eq!(pane.buffer_id, 8);
    assert_eq!(
        workbench.documents.position(pane.buffer_id, pane.view_id),
        Some((2, 0))
    );
    command(&mut workbench, &state, "jump-backward");
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 7);
    workbench
        .documents
        .registers()
        .set_search_pattern("beta symbol".into());
    command(&mut workbench, &state, "search-next");
    assert_eq!(workbench.active_pane().unwrap(), pane);
    assert_eq!(
        workbench.documents.position(pane.buffer_id, pane.view_id),
        Some((1, 10))
    );
    command(&mut workbench, &state, "goto-file-start");
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 7);
}

#[test]
fn unified_project_diff_visits_deletions_on_both_sides_of_a_file_boundary() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt", "beta.txt"]);
    command(&mut workbench, &state, "git.diff.layout.unified");
    let [alpha] = comparison_reads(&workbench).try_into().unwrap();
    publish_comparison(
        &mut workbench,
        &state,
        &alpha,
        7,
        GitComparison::UnstagedDeletion {
            target: alpha.3.clone(),
            baseline: index_snapshot("alpha.txt", &"a".repeat(40), "removed first\nremoved end"),
        },
    );
    workbench.documents.requests();
    publish_project_snapshot(&mut workbench, &state, 7, alpha.2, "");
    project_frame_with_deletion(&mut workbench, &state, "removed end");
    let [beta] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &beta,
        8,
        "removed start\nnext",
        "next",
    );
    project_frame_with_deletion(&mut workbench, &state, "removed start");
    command(&mut workbench, &state, "focus-right");

    for (key, buffer, row) in [("j", 7, 1), ("j", 8, 0), ("k", 7, 1)] {
        workbench.key(key, &state, 100).unwrap();
        let (text, pane) = workbench.active_git_baseline().unwrap();
        assert_eq!(
            (pane.buffer_id, text.view(BASELINE_VIEW).cursor().0),
            (buffer, row)
        );
    }
}

#[test]
fn project_diff_reserves_a_read_for_navigation_and_retries_the_latest_selection() {
    let (mut workbench, state) = open_project_diff_for(&["a", "b", "c", "d", "e"]);
    workbench.render(&state, 100, 20).unwrap();
    let [first, second, third] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(
        [
            first.3.path.as_str(),
            second.3.path.as_str(),
            third.3.path.as_str()
        ],
        ["a", "b", "c"]
    );
    for _ in 0..3 {
        command(&mut workbench, &state, "data.move-down");
    }
    let [fourth] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(fourth.3.path, "d");
    command(&mut workbench, &state, "data.move-down");
    workbench.render(&state, 100, 20).unwrap();
    assert!(comparison_reads(&workbench).is_empty());

    publish_project_file(&mut workbench, &state, &third, 9, "old c\n", "new c\n");
    let [selected] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(selected.3.path, "e");
    show_project_file(&mut workbench, &state, &selected, 11, "old e\n", "new e\n");
    assert_eq!(project_pane(&workbench).buffer_id, 11);
}

#[test]
fn scrolling_a_diff_reveals_the_selected_file_in_a_short_inactive_sidebar() {
    let (mut workbench, state) = project_diff_with_collapsed_sidebar_directory();
    let sidebar = workbench.active_pane().unwrap().view_id;
    command(&mut workbench, &state, "hsplit");
    let focused = workbench.active_pane();
    let frame = workbench.render(&state, 100, 10).unwrap();
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::ScrollDown,
        "alpha live",
    );
    assert_eq!(workbench.active_pane(), focused);
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("directory:z")
    );

    workbench.focus_pane(sidebar);
    let frame = workbench.render(&state, 100, 10).unwrap();
    let (_, area) = workbench
        .pane_rectangles(100, 10)
        .into_iter()
        .find(|(pane, _)| pane.view_id == sidebar)
        .unwrap();
    assert!(frame.rows.iter().enumerate().any(|(row, line)| {
        let text: String = line.spans.iter().map(|span| span.text.as_str()).collect();
        text.find("beta.txt")
            .is_some_and(|offset| area.contains(text[..offset].width(), row))
    }));
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:z/beta.txt")
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The same staged symbol is selected before and after a stale result so the test can follow focus, refreshed identity, and the eventual source line."
)]
fn reselecting_a_stale_project_symbol_jumps_to_its_refreshed_worktree_source_line() {
    let state = SessionSnapshot::default();
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 6)),
        ..Default::default()
    };
    text_bindings(&mut workbench);
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    publish_project_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        git_worktree_snapshot(&state, &["a.rs", "z.rs"], &["z.rs"], &["a.rs"]),
        &[],
    );
    let [first] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(
        &mut workbench,
        &state,
        &first,
        7,
        "old a\n",
        &format!("fn duplicate() {{}}\n{}", "// context\n".repeat(50)),
    );
    assert!(comparison_reads(&workbench).is_empty());
    assert!(workbench.git_sidebar_focused());

    for key in ["space", "o"] {
        assert!(workbench.key(key, &state, 100).unwrap().is_empty());
    }
    let (symbols_id, targets) = workbench
        .pages
        .take_requests()
        .into_iter()
        .find_map(|message| match message {
            ClientMessage::Resource {
                request:
                    ResourceRequest::ProjectSymbols {
                        subscription_id,
                        targets,
                    },
            } => Some((subscription_id, targets)),
            _ => None,
        })
        .expect("expected a symbol scan covering both Project Diff files");
    assert_eq!(
        targets
            .iter()
            .map(|(side, target)| (*side, target.path.as_str()))
            .collect::<Vec<_>>(),
        [(DiffSide::Unstaged, "a.rs"), (DiffSide::Unstaged, "z.rs")]
    );
    let symbols = targets
        .into_iter()
        .enumerate()
        .map(|(index, (side, target))| ProjectSymbol {
            side,
            target,
            source: zess_plugin::SymbolSourceFingerprint(
                [u8::try_from(index).expect("the fixture document count fits the fingerprint byte");
                    16],
            ),
            symbol: zess_plugin::OutlineSymbol {
                id: "function:duplicate".into(),
                name: "duplicate".into(),
                kind: "function_item".into(),
                line: index * 11,
                column: 0,
                depth: 0,
            },
        })
        .collect::<Vec<_>>();
    publish_git_update(
        &mut workbench,
        &state,
        symbols_id,
        0,
        ResourceUpdateKind::ProjectSymbols(symbols.clone()),
        Vec::new(),
        None,
    );
    let frame = workbench.render(&state, 100, 12).unwrap();
    hit(&frame, "a.rs:1  function_item duplicate");
    hit(&frame, "z.rs:12  function_item duplicate");
    workbench.pages.filter(Some(&PageFilter {
        kind: FilterKind::Plain,
        text: "z.rs".into(),
    }));
    assert!(workbench.key("Enter", &state, 100).unwrap().is_empty());
    let [second] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(second.2, DiffSide::Unstaged);
    assert_eq!(second.3.path, "z.rs");
    let rejected = publish_git_update(
        &mut workbench,
        &state,
        second.0,
        second.1,
        ResourceUpdateKind::GitComparison(GitComparisonOutcome::Unavailable(
            GitComparisonUnavailable::Failed {
                error: zess_error::ErrorReport::message("The source has changed"),
            },
        )),
        Vec::new(),
        None,
    );
    assert!(matches!(rejected.as_slice(), [Effect::Notice(_)]));
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 7);
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:a.rs")
    );
    let refreshed = workbench.pages.subscription().unwrap();
    assert_ne!(refreshed, symbols_id);
    assert!(
        workbench
            .pages
            .take_requests()
            .iter()
            .any(|message| matches!(
                message, ClientMessage::Resource {
                    request: ResourceRequest::ProjectSymbols { subscription_id, .. }
                } if *subscription_id == refreshed
            ))
    );
    let mut symbols = symbols;
    symbols[1].symbol.line = 12;
    symbols[1].source = zess_plugin::SymbolSourceFingerprint([2; 16]);
    publish_git_update(
        &mut workbench,
        &state,
        refreshed,
        0,
        ResourceUpdateKind::ProjectSymbols(symbols),
        Vec::new(),
        None,
    );
    assert!(workbench.key("Enter", &state, 100).unwrap().is_empty());
    let [second] = comparison_reads(&workbench).try_into().unwrap();
    let context = format!(
        "{}fn duplicate() {{}}\n{}",
        "// leading context\n".repeat(11),
        "// trailing context\n".repeat(8)
    );
    publish_git_update(
        &mut workbench,
        &state,
        second.0,
        second.1,
        ResourceUpdateKind::GitComparison(GitComparisonOutcome::Symbol {
            document: GitComparisonDocument {
                buffer_id: 8,
                comparison: GitComparison::Unstaged {
                    target: second.3.clone(),
                    baseline: index_snapshot(
                        "z.rs",
                        &"a".repeat(40),
                        &format!("new z\n{context}new tail"),
                    ),
                },
            },
            version: 1,
        }),
        Vec::new(),
        None,
    );
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 7);
    workbench.documents.requests();
    workbench
        .apply_document(
            DocumentEvent::Snapshot(DocumentSnapshot {
                buffer_id: 8,
                version: 1,
                modified: false,
                readonly: false,
                language: Some("rust".into()),
                path: None,
                text: format!("new z\n{context}new tail"),
                history: zess_protocol::document::DocumentHistory::default(),
            }),
            &state,
        )
        .unwrap();
    let [index] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &index,
        9,
        &format!("old z\n{context}old tail"),
        &format!("new z\n{context}new tail"),
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let frame = loop {
        workbench.poll_git_comparison();
        let frame = workbench.render(&state, 100, 12).unwrap();
        if workbench.documents.position(8, 1) == Some((12, 0)) {
            break frame;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "hidden symbol was not revealed"
        );
        std::thread::yield_now();
    };
    assert!(workbench.active_git_project());
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 8);
    assert_eq!(hit(&frame, "fn duplicate() {}").1, 4);
    assert_eq!(frame.cursor.unwrap().1, 4);
    assert!(!workbench.documents.text(8).unwrap().readonly());
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:z.rs")
    );
}

fn open_file_diff(baseline: &str, current: &str) -> (Workbench, SessionSnapshot, Frame) {
    let (mut workbench, mut state, pane) = workbench_with_a_modified_document();
    state.editor_options.mouse = true;
    state.editor_options.scroll_lines = 1;
    workbench
        .apply_document(
            DocumentEvent::Snapshot(DocumentSnapshot {
                buffer_id: pane.buffer_id,
                version: 2,
                modified: false,
                readonly: false,
                language: None,
                path: Some("/repo/note.txt".into()),
                text: current.into(),
                history: zess_protocol::document::DocumentHistory::default(),
            }),
            &state,
        )
        .unwrap();
    command(&mut workbench, &state, "git.diff");
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_comparison(
        &mut workbench,
        &state,
        &read,
        pane.buffer_id,
        GitComparison::Unstaged {
            target: read.3.clone(),
            baseline: index_snapshot("note.txt", "index", baseline),
        },
    );
    let frame = project_frame_with_deletion(&mut workbench, &state, "old first");
    (workbench, state, frame)
}

fn unified_added_lines(project: bool) -> (Workbench, SessionSnapshot) {
    let current = numbered_lines("added", 1..=85);
    let baseline = "old first\n";
    let (mut workbench, state) = if project {
        let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
        let [read] = comparison_reads(&workbench).try_into().unwrap();
        publish_project_file(&mut workbench, &state, &read, 7, baseline, &current);
        project_frame_with_deletion(&mut workbench, &state, "old first");
        command(&mut workbench, &state, "focus-right");
        (workbench, state)
    } else {
        let (workbench, state, _) = open_file_diff(baseline, &current);
        (workbench, state)
    };
    command(&mut workbench, &state, "git.diff.layout.unified");
    (workbench, state)
}

#[test]
fn search_centers_visible_and_offscreen_matches_in_unified_file_and_project_diffs() {
    // Project headers scroll with the text. A single file keeps its header on row 0.
    for (project, expected_row) in [(true, 4), (false, 5)] {
        let (mut workbench, state) = unified_added_lines(project);
        let before = workbench.render(&state, 100, 12).unwrap();
        for kind in [MouseKind::Press, MouseKind::Release] {
            mouse(&mut workbench, &state, &before, kind, "added 03");
        }
        for target in ["added 50", "added 53"] {
            workbench
                .documents
                .registers()
                .set_search_pattern(target.into());
            command(&mut workbench, &state, "search-next");
            let frame = workbench.render(&state, 100, 12).unwrap();
            assert_eq!(hit(&frame, target).1, expected_row, "project = {project}");
            assert_eq!(frame.cursor.unwrap().1, expected_row, "project = {project}");
        }
    }
}

#[test]
fn jumping_back_tracks_the_scrolled_top_of_an_added_run_across_edits() {
    for project in [true, false] {
        let (mut workbench, mut state) = unified_added_lines(project);
        let before = workbench.render(&state, 100, 12).unwrap();
        for kind in [MouseKind::Press, MouseKind::Release] {
            mouse(&mut workbench, &state, &before, kind, "added 03");
        }
        state.editor_options.scroll_lines = if project { 31 } else { 29 };
        mouse(
            &mut workbench,
            &state,
            &before,
            MouseKind::ScrollDown,
            "added 03",
        );
        let scrolled = workbench.render(&state, 100, 12).unwrap();
        let top = u16::from(!project);
        assert_eq!(hit(&scrolled, "added 30").1, top);
        assert!(scrolled.cursor.is_none());

        command(&mut workbench, &state, "goto-file-start");
        workbench.render(&state, 100, 12).unwrap();
        let pane = workbench.active_pane().unwrap();
        workbench
            .documents
            .edit(pane.buffer_id, pane.view_id, |text| {
                text.replace_line_range(pane.view_id, 0..0, "prefix A\nprefix B\n".into())
            })
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            workbench.poll_git_comparison();
            let frame = workbench.render(&state, 100, 12).unwrap();
            if frame
                .rows
                .iter()
                .any(|row| fixtures::row_text(row).contains("3 added 01"))
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the comparison did not show the original first line at line 3"
            );
            std::thread::yield_now();
        }
        command(&mut workbench, &state, "jump-backward");
        let restored = workbench.render(&state, 100, 12).unwrap();
        assert_eq!(hit(&restored, "added 30").1, top, "project = {project}");
        assert!(restored.cursor.is_none());
    }
}

#[test]
fn single_file_split_keeps_both_sides_of_a_hunk_visible_after_a_long_deletion() {
    let context = "context\n".repeat(30);
    let removed = "removed\n".repeat(12);
    let (mut workbench, state, _) = open_file_diff(
        &format!("old first\n{context}{removed}gap\nold target\n{context}"),
        &format!("new first\n{context}gap\nnew target\n{context}"),
    );
    command(&mut workbench, &state, HunkMotion::Last.id());
    let frame = workbench.render(&state, 100, 13).unwrap();
    assert_eq!(hit(&frame, "old target").1, 5);
    assert_eq!(hit(&frame, "new target").1, 5);

    command(&mut workbench, &state, "jump-backward");
    let frame = workbench.render(&state, 100, 13).unwrap();
    assert_eq!(hit(&frame, "old first").1, 1);
    command(&mut workbench, &state, "jump-forward");
    for _ in 0..2 {
        let frame = workbench.render(&state, 100, 13).unwrap();
        assert_eq!(hit(&frame, "old target").1, 5);
        assert_eq!(hit(&frame, "new target").1, 5);
        assert_eq!(frame.cursor, Some(hit(&frame, "new target")));
    }
}

#[test]
fn returning_from_source_restores_the_file_viewport_after_comparison_publication() {
    let context = "context\n".repeat(30);
    let removed = "removed\n".repeat(12);
    let baseline = format!("old first\n{context}{removed}gap\nold target\n{context}");
    let current = format!("new first\n{context}gap\nnew target\n{context}");
    for layout in ["git.diff.layout.split", "git.diff.layout.unified"] {
        let (mut workbench, state, _) = open_file_diff(&baseline, &current);
        command(&mut workbench, &state, layout);
        command(&mut workbench, &state, HunkMotion::Last.id());
        let before = workbench.render(&state, 100, 13).unwrap();
        let old = hit(&before, "old target");
        let new = hit(&before, "new target");
        assert_eq!(before.cursor, Some(new));

        let effects = command(&mut workbench, &state, "preview.open-source");
        let Some(Effect::DocumentJump {
            source,
            action: CommandAction::OpenComparisonSource { .. },
        }) = effects.into_iter().next()
        else {
            panic!("opening the comparison source should request a document location");
        };
        let buffer_id = source.pane.buffer_id;
        workbench
            .document_location_opened(source, buffer_id, Some(0), 2, &state)
            .unwrap();
        command(&mut workbench, &state, "jump-backward");
        let [read] = comparison_reads(&workbench).try_into().unwrap();
        publish_comparison(
            &mut workbench,
            &state,
            &read,
            buffer_id,
            GitComparison::Unstaged {
                target: read.3.clone(),
                baseline: index_snapshot("note.txt", "index", &baseline),
            },
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !workbench.active_git_comparison() {
            workbench.poll_git_comparison();
            workbench.poll_git_jump(&state).unwrap();
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        let after = workbench.render(&state, 100, 13).unwrap();
        assert_eq!(hit(&after, "old target"), old);
        assert_eq!(hit(&after, "new target"), new);
        assert_eq!(after.cursor, Some(new));
    }
}

#[test]
fn cancelling_or_jumping_back_from_search_restores_the_unified_diff_viewport() {
    let context = "context\n".repeat(30);
    let (mut workbench, state, _) = open_file_diff(
        &format!("old first\n{context}target"),
        &format!("new first\n{context}target"),
    );
    git_filter_bindings(&mut workbench);
    command(&mut workbench, &state, "git.diff.layout.unified");
    let frame = workbench.render(&state, 100, 13).unwrap();
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::ScrollUp,
        "new first",
    );
    let before = workbench.render(&state, 100, 13).unwrap();
    assert_eq!(hit(&before, "old first").1, 1);

    for key in ["Esc", "Enter"] {
        command(&mut workbench, &state, "search-forward");
        workbench.paste("target", &state).unwrap();
        hit(&workbench.render(&state, 100, 13).unwrap(), "target");
        workbench.key(key, &state, 100).unwrap();
        if key == "Enter" {
            command(&mut workbench, &state, "jump-backward");
        }
        let after = workbench.render(&state, 100, 13).unwrap();
        assert_eq!(hit(&after, "old first").1, 1);
        assert_eq!(after.cursor, before.cursor);
    }
}

#[test]
fn horizontal_motion_resumes_following_after_returning_to_a_scrolled_unified_diff() {
    let context = numbered_lines("context", 1..30);
    let (mut workbench, mut state, _) = open_file_diff(
        &format!("old first\n{context}"),
        &format!("new first\n{context}"),
    );
    command(&mut workbench, &state, "git.diff.layout.unified");
    let frame = workbench.render(&state, 100, 13).unwrap();
    state.editor_options.scroll_lines = 4;
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::ScrollDown,
        "new first",
    );
    let scrolled = workbench.render(&state, 100, 13).unwrap();
    assert_eq!(scrolled.cursor, None);
    command(&mut workbench, &state, "goto-file-end");
    workbench.render(&state, 100, 13).unwrap();
    command(&mut workbench, &state, "jump-backward");
    let restored = workbench.render(&state, 100, 13).unwrap();
    assert_eq!(restored.cursor, None);
    assert_eq!(hit(&restored, "context 04"), hit(&scrolled, "context 04"));

    command(&mut workbench, &state, "move-right");
    let moved = workbench.render(&state, 100, 13).unwrap();
    assert_eq!(moved.cursor, Some(hit(&moved, "ew first")));
}

#[test]
fn single_file_unified_scroll_respects_a_centered_deletion_near_the_end() {
    let context = "context\n".repeat(5);
    let (mut workbench, state, _) = open_file_diff(
        &format!("header\nold first\n{context}removed one\nremoved two\ntail"),
        &format!("header\nnew first\n{context}tail"),
    );
    command(&mut workbench, &state, "git.diff.layout.unified");
    let before = workbench.render(&state, 100, 13).unwrap();
    assert_eq!(hit(&before, "removed two").1, 10);
    command(&mut workbench, &state, HunkMotion::Last.id());
    let frame = workbench.render(&state, 100, 13).unwrap();
    assert_eq!(frame.cursor, Some(hit(&frame, "removed one")));
    assert_eq!(hit(&frame, "removed two").1, 6);
    let next = workbench.render(&state, 100, 13).unwrap();
    assert_eq!(next.cursor, frame.cursor);
    mouse(
        &mut workbench,
        &state,
        &next,
        MouseKind::ScrollDown,
        "removed one",
    );
    let down = workbench.render(&state, 100, 13).unwrap();
    assert_eq!(hit(&down, "removed two").1, 6);
    mouse(
        &mut workbench,
        &state,
        &down,
        MouseKind::ScrollUp,
        "removed one",
    );
    let up = workbench.render(&state, 100, 13).unwrap();
    assert_eq!(hit(&up, "removed two").1, 7);
    let next = workbench.render(&state, 100, 13).unwrap();
    assert_eq!(hit(&next, "removed two").1, 7);
}

#[test]
fn single_file_range_staging_centers_the_next_addition_in_the_same_hunk() {
    let baseline = "head\nsecond\ncontext\ntail\nold first\n";
    let live = format!(
        "head\nsecond\n{}context\ntail\nnew last\n",
        numbered_lines("added", 1..=40)
    );
    let (mut workbench, state, _) = open_file_diff(baseline, &live);
    for _ in 0..2 {
        command(&mut workbench, &state, "move-down");
    }
    command(&mut workbench, &state, "select-mode");
    for _ in 0..14 {
        command(&mut workbench, &state, "select-lines");
    }
    command(&mut workbench, &state, "git.diff.stage-hunk");
    assert!(!workbench.git_has_selection(&state));
    let requests = workbench.documents.requests();
    let [
        DocumentRequest::Stage {
            buffer_id,
            sequence,
            version,
            request,
        },
    ] = requests.as_slice()
    else {
        panic!("expected a single stage request for the selected additions");
    };
    let written = format!(
        "head\nsecond\n{}context\ntail\nold first\n",
        numbered_lines("added", 1..=14)
    );
    assert_eq!(
        zess_git::stage_changes(baseline, &live, &request.changes).unwrap(),
        written
    );
    let files = ["note.txt"];
    workbench
        .apply_document(
            DocumentEvent::Staged {
                buffer_id: *buffer_id,
                sequence: *sequence,
                version: *version,
                snapshot: index_snapshot("note.txt", "written", &written),
                git_worktree: Ok(git_stage_update(
                    git_worktree_snapshot(&state, &files, &files, &files),
                    None,
                )),
            },
            &state,
        )
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let frame = loop {
        workbench.poll_git_comparison();
        let frame = workbench.render(&state, 100, 12).unwrap();
        if workbench.documents.position(*buffer_id, 1) == Some((16, 0)) {
            break frame;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    };
    let row = frame.cursor.unwrap().1;
    assert_eq!(row, hit(&frame, "added 15").1);
    assert!(row.abs_diff(5) <= 1, "cursor on screen row {row}");
}

#[test]
fn single_file_stage_advances_to_a_deletion_unless_the_user_navigated() {
    for interaction in [None, Some(MouseKind::Press), Some(MouseKind::ScrollDown)] {
        let context = "context\n".repeat(20);
        let current = format!("new first\n{context}tail");
        let baseline = format!("old first\nold extra\n{context}removed\ntail");
        let (mut workbench, state, before) = open_file_diff(&baseline, &current);
        command(&mut workbench, &state, "git.diff.stage-hunk");
        let [
            DocumentRequest::Stage {
                buffer_id,
                sequence,
                version,
                ..
            },
        ] = workbench.documents.requests()[..]
        else {
            panic!("expected a document stage request");
        };
        if let Some(kind) = interaction {
            mouse(&mut workbench, &state, &before, kind, "old first");
        }
        let written = index_snapshot(
            "note.txt",
            "written",
            &format!("new first\n{context}removed\ntail"),
        );
        workbench
            .apply_document(
                DocumentEvent::Staged {
                    buffer_id,
                    sequence,
                    version,
                    snapshot: written,
                    git_worktree: Ok(git_stage_update(
                        git_worktree_snapshot(&state, &["note.txt"], &["note.txt"], &["note.txt"]),
                        None,
                    )),
                },
                &state,
            )
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let frame = loop {
            workbench.poll_git_comparison();
            let frame = workbench.render(&state, 100, 12).unwrap();
            if !frame.rows.iter().any(|row| {
                row.spans
                    .iter()
                    .map(|span| span.text.as_str())
                    .collect::<String>()
                    .contains("old extra")
            }) {
                break frame;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the updated Index should be available"
            );
            std::thread::yield_now();
        };
        match interaction {
            None => assert_eq!(frame.cursor, Some(hit(&frame, "removed"))),
            Some(MouseKind::Press) => assert_eq!(frame.cursor, Some(hit(&before, "old first"))),
            Some(MouseKind::ScrollDown) => {
                assert_eq!(hit(&frame, "context").1, 1);
                assert!(workbench.active_git_baseline().is_none());
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn project_hunk_navigation_visits_deletions_and_insertions_on_their_source_lines() {
    let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "header\nremoved\nmiddle\ntail\n",
        "header\nmiddle\nadded\ntail\n",
    );
    project_frame_with_deletion(&mut workbench, &state, "removed");
    command(&mut workbench, &state, "git.sidebar.focus-editor");

    for motion in [HunkMotion::Next, HunkMotion::Previous] {
        command(&mut workbench, &state, motion.id());
        let (baseline, _) = workbench.active_git_baseline().unwrap();
        assert_eq!(
            baseline
                .view(crate::pages::live_diff::BASELINE_VIEW)
                .cursor()
                .0,
            1
        );
        command(&mut workbench, &state, HunkMotion::Next.id());
        assert!(workbench.active_git_baseline().is_none());
        assert_eq!(workbench.documents.position(7, 1).unwrap().0, 2);
    }
    command(&mut workbench, &state, HunkMotion::Next.id());
    assert!(workbench.active_git_baseline().is_none());
    assert_eq!(workbench.documents.position(7, 1).unwrap().0, 2);

    command(&mut workbench, &state, "move-up");
    assert_eq!(workbench.documents.position(7, 1).unwrap().0, 1);
    command(&mut workbench, &state, "git.diff.stage-hunk");
    assert!(workbench.documents.requests().is_empty());
    assert_eq!(workbench.documents.position(7, 1).unwrap().0, 2);
}

#[test]
fn project_hunk_navigation_centers_deletions_that_fit_and_shows_the_start_of_taller_ones() {
    // The header, first change and six context lines leave two of ten rows visible.
    for (deleted, expected_row) in [(2, 4), (4, 3), (11, 2)] {
        let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
        let [read] = comparison_reads(&workbench).try_into().unwrap();
        let context = "one\ntwo\nthree\nfour\nfive\nsix\n";
        let removed = "removed\n".repeat(deleted);
        publish_project_file(
            &mut workbench,
            &state,
            &read,
            7,
            &format!("old first\n{context}{removed}tail"),
            &format!("new first\n{context}tail"),
        );
        let frame = project_frame_with_deletion(&mut workbench, &state, "old first");
        assert_eq!(hit(&frame, "removed").1, 8);
        command(&mut workbench, &state, "git.sidebar.focus-editor");

        command(&mut workbench, &state, HunkMotion::Next.id());
        let frame = workbench.render(&state, 100, 12).unwrap();
        assert_eq!(frame.cursor, Some(hit(&frame, "removed")));
        assert_eq!(
            hit(&frame, "removed").1,
            expected_row,
            "{deleted} deletions"
        );

        command(&mut workbench, &state, HunkMotion::Previous.id());
        workbench.render(&state, 100, 12).unwrap();
        command(&mut workbench, &state, "jump-backward");
        let frame = workbench.render(&state, 100, 12).unwrap();
        assert_eq!(hit(&frame, "removed").1, expected_row);
        assert_eq!(frame.cursor, Some(hit(&frame, "removed")));
    }
}

#[test]
fn project_text_jump_reveals_a_visible_cursor_after_resize_but_respects_wheel_scrolling() {
    let (mut workbench, mut state) = open_project_diff_for(&["note.txt"]);
    state.editor_options.scroll_lines = 4;
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let context = "one\ntwo\nthree\nfour\nfive\nsix\n";
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        &format!("old first\n{context}removed\nremoved two\n{context}old last"),
        &format!("new first\n{context}{context}new last"),
    );
    project_frame_with_deletion(&mut workbench, &state, "old first");
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    command(&mut workbench, &state, HunkMotion::Next.id());
    let frame = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(frame.cursor, Some(hit(&frame, "removed")));
    assert_eq!(hit(&frame, "removed").1, 4);

    command(&mut workbench, &state, "goto-file-start");
    let start = workbench.render(&state, 100, 6).unwrap();
    assert_eq!(start.cursor, Some(hit(&start, "old first")));
    command(&mut workbench, &state, "jump-backward");
    let frame = workbench.render(&state, 100, 6).unwrap();
    assert_eq!(frame.cursor, Some(hit(&frame, "removed")));

    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::ScrollDown,
        "removed",
    );
    let scrolled = workbench.render(&state, 100, 6).unwrap();
    assert_eq!(scrolled.cursor, None);
    assert_eq!(hit(&scrolled, "removed two").1, 0);
    command(&mut workbench, &state, "goto-file-start");
    let start = workbench.render(&state, 100, 6).unwrap();
    assert_eq!(start.cursor, Some(hit(&start, "old first")));
    command(&mut workbench, &state, "jump-backward");
    let frame = workbench.render(&state, 100, 6).unwrap();
    assert_eq!(frame.cursor, None);
    assert_eq!(hit(&frame, "removed two").1, 0);

    command(&mut workbench, &state, "move-right");
    let moved = workbench.render(&state, 100, 6).unwrap();
    assert_eq!(moved.cursor, Some(hit(&moved, "emoved")));
}

#[test]
fn project_hunk_navigation_centers_both_sides_of_a_wrapped_replacement() {
    for layout in ["git.diff.layout.split", "git.diff.layout.unified"] {
        let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
        let [read] = comparison_reads(&workbench).try_into().unwrap();
        let context = "context\n".repeat(35);
        let long_line = "x".repeat(100);
        publish_project_file(
            &mut workbench,
            &state,
            &read,
            7,
            &format!("old first\n{context}old target {long_line}\ntail"),
            &format!("new first\n{context}new target\ntail"),
        );
        project_frame_with_deletion(&mut workbench, &state, "old first");
        command(&mut workbench, &state, "git.sidebar.focus-editor");
        command(&mut workbench, &state, layout);
        command(&mut workbench, &state, HunkMotion::Next.id());
        let frame = workbench.render(&state, 100, 12).unwrap();

        assert_eq!(frame.cursor, Some(hit(&frame, "new target")));
        let above = hit(&frame, "old target").1;
        let after = hit(&frame, "tail").1;
        assert!(
            after > above + 1,
            "the replacement should span multiple rows"
        );
        let below = 10 - after;
        assert!(
            above.abs_diff(below) <= 1,
            "{layout}: {above} above, {below} below"
        );
    }
}

#[test]
fn moving_before_render_cancels_the_hunk_reveal() {
    let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let context = "one\ntwo\nthree\nfour\nfive\n";
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        &format!("old opening\n{context}old first\ngap\ntail"),
        &format!("new opening\n{context}new first\ngap\nstart\nb\nc\nd\ntail"),
    );
    let frame = project_frame_with_deletion(&mut workbench, &state, "old first");
    let start = hit(&frame, "start");
    assert_eq!(start.1, 9);
    command(&mut workbench, &state, "git.sidebar.focus-editor");

    command(&mut workbench, &state, HunkMotion::Next.id());
    command(&mut workbench, &state, "move-down");
    command(&mut workbench, &state, "move-down");
    let frame = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(frame.cursor, Some(start));
}

#[test]
fn unified_hunk_navigation_keeps_the_cursor_visible_after_a_screenful_of_deletions() {
    let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let removed = "removed\n".repeat(12);
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        &format!("header\n{removed}tail"),
        "header\nreplacement\ntail",
    );
    command(&mut workbench, &state, "git.diff.layout.unified");
    project_frame_with_deletion(&mut workbench, &state, "removed");
    command(&mut workbench, &state, "git.sidebar.focus-editor");

    command(&mut workbench, &state, HunkMotion::Next.id());
    let frame = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(frame.cursor, Some(hit(&frame, "replacement")));
    assert_eq!(hit(&frame, "removed").1, 0);
}

#[test]
fn counted_hunk_navigation_skips_an_unavailable_file_and_keeps_the_worktree_cursor() {
    let state = SessionSnapshot::default();
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    text_bindings(&mut workbench);
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    publish_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        DiffSide::Staged,
        &["a.rs", "binary.dat", "z.rs"],
    );
    let [first] = comparison_reads(&workbench).try_into().unwrap();
    let mut context = String::new();
    for line in 1..=26 {
        writeln!(context, "context {line}").unwrap();
    }
    let first = publish_staged_worktree(
        &mut workbench,
        &state,
        &first,
        7,
        &format!("new first\n{context}new second\n"),
    );
    publish_project_file(
        &mut workbench,
        &state,
        &first,
        9,
        &format!("old first\n{context}old second\n"),
        &format!("new first\n{context}new second\n"),
    );
    project_frame_with_deletion(&mut workbench, &state, "old first");
    let mut reads = comparison_reads(&workbench);
    command(&mut workbench, &state, "focus-right");

    for key in ["2", "]", "g"] {
        assert!(workbench.key(key, &state, 100).unwrap().is_empty());
    }
    assert_eq!(workbench.active_document(&state).unwrap().buffer_id, 7);
    assert_eq!(workbench.documents.position(7, 1).unwrap().0, 0);
    reads.extend(comparison_reads(&workbench));
    let binary = reads
        .iter()
        .find(|read| read.3.path == "binary.dat")
        .unwrap();
    assert_eq!(binary.2, DiffSide::Unstaged);
    publish_comparison_outcome(
        &mut workbench,
        &state,
        binary,
        GitComparisonOutcome::Unavailable(GitComparisonUnavailable::Binary),
    );
    workbench.poll_git_comparison();
    reads.extend(comparison_reads(&workbench));
    let [_, last] = reads.try_into().unwrap();
    assert_eq!(last.3.path, "z.rs");
    assert_eq!(workbench.active_document(&state).unwrap().buffer_id, 7);

    let last = publish_staged_worktree(&mut workbench, &state, &last, 8, "header\nnew target\n");
    publish_project_file(
        &mut workbench,
        &state,
        &last,
        10,
        "header\nold target\n",
        "header\nnew target\n",
    );
    project_frame_with_deletion(&mut workbench, &state, "old target");
    let frame = workbench.render(&state, 100, 12).unwrap();
    let cursor_row = frame.cursor.unwrap().1;
    assert_eq!(cursor_row, hit(&frame, "new target").1);
    // A one-row hunk has four rows above and five below in the ten-row viewport.
    assert_eq!(cursor_row, 4);
    assert_eq!(workbench.active_document(&state).unwrap().buffer_id, 8);
    assert_eq!(workbench.documents.position(8, 1).unwrap().0, 1);
    assert!(!workbench.documents.text(8).unwrap().readonly());
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:z.rs")
    );
    for (prefix, key, buffer, line) in [("[", "g", 7, 27), ("[", "G", 7, 0), ("]", "G", 8, 1)] {
        for key in [prefix, key] {
            assert!(workbench.key(key, &state, 100).unwrap().is_empty());
        }
        assert_eq!(workbench.active_document(&state).unwrap().buffer_id, buffer);
        assert_eq!(workbench.documents.position(buffer, 1).unwrap().0, line);
    }
}

#[test]
fn jumping_back_rewraps_the_first_visible_character_of_the_project_diff() {
    for layout in ["git.diff.layout.split", "git.diff.layout.unified"] {
        let (mut workbench, mut state) = open_project_diff_for(&["note.txt"]);
        let [read] = comparison_reads(&workbench).try_into().unwrap();
        let run = (1000..1600).map(|n| n.to_string()).collect::<String>();
        let current = format!("start\nsecond\n{run}\n");
        publish_project_file(&mut workbench, &state, &read, 7, "old\n", &current);
        project_frame_with_deletion(&mut workbench, &state, "old");
        command(&mut workbench, &state, layout);
        let frame = workbench.render(&state, 100, 12).unwrap();
        for kind in [MouseKind::Press, MouseKind::Release] {
            mouse(&mut workbench, &state, &frame, kind, "second");
        }
        state.editor_options.scroll_lines = 9;
        mouse(
            &mut workbench,
            &state,
            &frame,
            MouseKind::ScrollDown,
            "second",
        );
        let scrolled = workbench.render(&state, 100, 12).unwrap();
        let row = fixtures::row_text(&scrolled.rows[0]);
        let digits = row
            .split(|c: char| !c.is_ascii_digit())
            .find(|word| word.len() > 8)
            .unwrap();
        let anchor = &digits[..8];
        assert!(scrolled.cursor.is_none());
        command(&mut workbench, &state, "goto-file-start");
        let start = workbench.render(&state, 155, 12).unwrap();
        assert_eq!(start.cursor, Some(hit(&start, "start")));
        command(&mut workbench, &state, "jump-backward");
        let restored = workbench.render(&state, 155, 12).unwrap();
        assert!(
            fixtures::row_text(&restored.rows[0]).contains(anchor),
            "{layout}: {anchor}, {:?}",
            fixtures::row_text(&restored.rows[0])
        );
        assert!(restored.cursor.is_none());
    }
}

#[test]
fn half_page_scroll_keeps_the_cursor_visible_inside_a_wrapped_line() {
    for layout in ["git.diff.layout.split", "git.diff.layout.unified"] {
        let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
        let [read] = comparison_reads(&workbench).try_into().unwrap();
        let current = format!("start {}\n", "x".repeat(1600));
        publish_project_file(&mut workbench, &state, &read, 7, "old\n", &current);
        project_frame_with_deletion(&mut workbench, &state, "old");
        command(&mut workbench, &state, layout);
        let frame = workbench.render(&state, 100, 12).unwrap();
        mouse(&mut workbench, &state, &frame, MouseKind::Press, "start");
        let pane = workbench.active_pane().unwrap();
        command(&mut workbench, &state, "page-half-down");
        let frame = workbench.render(&state, 100, 12).unwrap();
        assert!(frame.cursor.is_some(), "{layout}");
        let (row, column) = workbench.documents.position(7, pane.view_id).unwrap();
        assert_eq!(row, 0);
        assert!(column > 100, "{layout}: {column}");
        command(&mut workbench, &state, "page-half-up");
        let frame = workbench.render(&state, 100, 12).unwrap();
        assert_eq!(frame.cursor, Some(hit(&frame, "start")));
    }
}

#[test]
fn half_page_scroll_skips_wrap_padding_on_the_focused_side() {
    let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let baseline = format!("old {}\nend", "x".repeat(1600));
    publish_project_file(&mut workbench, &state, &read, 7, &baseline, "start\nend");
    let frame = project_frame_with_deletion(&mut workbench, &state, "old");
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "start");
    let pane = workbench.active_pane().unwrap();
    for (motion, row) in [("page-half-down", 1), ("page-half-up", 0)] {
        command(&mut workbench, &state, motion);
        let frame = workbench.render(&state, 100, 12).unwrap();
        assert!(frame.cursor.is_some());
        assert_eq!(
            workbench.documents.position(7, pane.view_id),
            Some((row, 0))
        );
    }
}
