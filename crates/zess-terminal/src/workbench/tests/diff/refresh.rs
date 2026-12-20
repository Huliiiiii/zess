use super::*;

#[test]
fn editing_a_project_diff_line_keeps_the_published_geometry_until_comparison_finishes() {
    use crate::workbench::git::CursorHunk;

    let (mut workbench, mut state) = show_folded_project_diff();
    state.editor_options.scroll_lines = 1;
    modal_diff_bindings(&mut workbench);
    let before = workbench.render(&state, 100, 12).unwrap();
    let fold = assert_fold_marker(&workbench, &before);
    let original = hit(&before, "old opening").1;
    let current = hit(&before, "new opening").1;
    assert!(matches!(
        workbench.git_cursor_hunk(&state),
        Some(CursorHunk::Exact(DiffSide::Unstaged))
    ));

    for key in ["i", "#", "Esc"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let waiting = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&waiting, "old opening").1, original);
    assert_eq!(hit(&waiting, "#new opening").1, current);
    assert_eq!(assert_fold_marker(&workbench, &waiting), fold);
    assert!(workbench.git_cursor_hunk(&state).is_none());

    mouse(
        &mut workbench,
        &state,
        &waiting,
        MouseKind::ScrollDown,
        "#new opening",
    );
    let scrolled = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&scrolled, "#new opening").1 + 1, current);
    mouse(
        &mut workbench,
        &state,
        &scrolled,
        MouseKind::ScrollUp,
        "#new opening",
    );

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        workbench.poll_git_comparison();
        if matches!(
            workbench.git_cursor_hunk(&state),
            Some(CursorHunk::Exact(DiffSide::Unstaged))
        ) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the edited comparison should finish"
        );
        std::thread::yield_now();
    }
    let updated = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&updated, "old opening").1, original);
    assert_eq!(hit(&updated, "#new opening").1, current);
    assert_eq!(assert_fold_marker(&workbench, &updated), fold);
}

#[test]
fn the_gutter_keeps_its_marks_until_the_read_after_an_invalidation_finishes() {
    let (mut workbench, state, pane) = workbench_with_a_modified_document();
    let cold = workbench.render(&state, 100, 18).unwrap();
    let (cold_column, cold_row) = hit(&cold, "worktree");
    assert_eq!(span_at(&cold, 0, cold_row).style, "linenr");
    let [initial] = comparison_reads(&workbench).try_into().unwrap();
    let (subscription, generation, side, target, _) = &initial;
    assert_eq!(
        (*side, target.path.as_str()),
        (DiffSide::Unstaged, "note.txt")
    );
    let baseline = |oid, text| GitComparison::Unstaged {
        target: target.clone(),
        baseline: index_snapshot(&target.path, oid, text),
    };
    publish_comparison(
        &mut workbench,
        &state,
        &initial,
        pane.buffer_id,
        baseline("old", "index\n"),
    );
    wait_for_file_gutter_mark(&mut workbench, &state, pane);
    let invalidate = |workbench: &mut Workbench, generation| {
        publish_git_update(
            workbench,
            &state,
            *subscription,
            generation,
            ResourceUpdateKind::Page,
            vec![HostRequest::RefreshGitGutter],
            None,
        );
    };
    invalidate(&mut workbench, *generation);
    let [superseded] = comparison_reads(&workbench).try_into().unwrap();
    invalidate(&mut workbench, superseded.1);
    invalidate(&mut workbench, superseded.1);
    assert!(comparison_reads(&workbench).is_empty());

    publish_comparison(
        &mut workbench,
        &state,
        &superseded,
        pane.buffer_id,
        baseline("superseded", "worktree\n"),
    );
    let frame = workbench.render(&state, 100, 18).unwrap();
    let (column, row) = hit(&frame, "worktree");
    assert_eq!(column, cold_column);
    assert_eq!(span_at(&frame, 0, row).style, "diff.added.gutter");
    assert_eq!(span_at(&frame, column, row).style, "selection");
    assert!(span_at(&frame, column + 1, row).style.is_empty());
    let [fresh] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(fresh.0, *subscription);
    assert!(fresh.1 > superseded.1);
    assert_eq!((&fresh.2, &fresh.3), (side, target));

    let fresh_baseline = index_snapshot(&target.path, "fresh", "current\n");
    publish_comparison(
        &mut workbench,
        &state,
        &fresh,
        pane.buffer_id,
        GitComparison::Unstaged {
            target: target.clone(),
            baseline: fresh_baseline.clone(),
        },
    );
    command(&mut workbench, &state, "diff.apply-selection");
    let requests = workbench.documents.requests();
    assert!(matches!(
        requests.as_slice(),
        [DocumentRequest::Stage { buffer_id, request, .. }]
            if (*buffer_id, &request.index) == (pane.buffer_id, &fresh_baseline.index)
    ));
}
