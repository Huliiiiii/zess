use super::*;

#[test]
fn committing_the_focused_hunk_folds_its_context_and_keeps_the_unstaged_hunk_actionable() {
    let files = ["note.txt"];
    let state = SessionSnapshot::default();
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    text_bindings(&mut workbench);
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    publish_project_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        git_worktree_snapshot(&state, &files, &files, &files),
        &[],
    );
    let baseline = numbered_lines("line", 1..=90);
    let index = baseline.replace("line 20", "committed");
    let current = index.replace("line 80", "pending");
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(&mut workbench, &state, &read, 7, &index, &current);
    workbench.render(&state, 100, 30).unwrap();
    let [staged] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(&mut workbench, &state, &staged, 9, &baseline, &index);
    command(&mut workbench, &state, "git.diff.layout.split");
    let before = project_frame_with_deletion_at_height(&mut workbench, &state, "line 20", 30);
    mouse(
        &mut workbench,
        &state,
        &before,
        MouseKind::Press,
        "committed",
    );
    assert_eq!(workbench.documents.position(7, 1).unwrap().0, 19);

    command(&mut workbench, &state, "git.diff.show-unstaged");
    let unstaged = workbench.render(&state, 100, 30).unwrap();
    assert_eq!(unstaged.cursor.unwrap().1, hit(&unstaged, "committed").1);
    command(&mut workbench, &state, "git.diff.show-unstaged");
    let combined = workbench.render(&state, 100, 30).unwrap();
    hit(&combined, "line 20");

    for refreshed in [&[][..], &files[..]] {
        let generation = sidebar_generation(&workbench);
        publish_project_sidebar(
            &mut workbench,
            &state,
            subscription,
            generation,
            git_worktree_snapshot(&state, &files, &[], &files),
            refreshed,
        );
        if !refreshed.is_empty() {
            let [read] = comparison_reads(&workbench).try_into().unwrap();
            publish_comparison(
                &mut workbench,
                &state,
                &read,
                7,
                GitComparison::Unstaged {
                    target: read.3.clone(),
                    baseline: index_snapshot("note.txt", &"a".repeat(40), &index),
                },
            );
        }
        let frame = wait_for_diff_text(&mut workbench, &state, "line 20", false);
        assert_committed_fold(&workbench, &state, &frame);
    }

    command(&mut workbench, &state, HunkMotion::Next.id());
    assert!(matches!(
        workbench.git_cursor_hunk(&state),
        Some(crate::workbench::git::CursorHunk::Exact(DiffSide::Unstaged))
    ));
    let frame = workbench.render(&state, 100, 30).unwrap();
    assert_eq!(frame.cursor.unwrap().1, hit(&frame, "pending").1);
    assert!(
        !frame
            .rows
            .iter()
            .any(|row| fixtures::row_text(row).contains("committed"))
    );

    command(&mut workbench, &state, "jump-backward");
    let restored = workbench.render(&state, 100, 30).unwrap();
    assert_committed_fold(&workbench, &state, &restored);

    modal_diff_bindings(&mut workbench);
    command(&mut workbench, &state, "search-forward");
    workbench.paste("line 40", &state).unwrap();
    let preview = workbench.render(&state, 100, 30).unwrap();
    assert_eq!(workbench.documents.position(7, 1).unwrap().0, 39);
    hit(&preview, "line 40");
    workbench.key("Esc", &state, 100).unwrap();
    let cancelled = workbench.render(&state, 100, 30).unwrap();
    assert_committed_fold(&workbench, &state, &cancelled);
}

fn assert_committed_fold(workbench: &Workbench, state: &SessionSnapshot, frame: &Frame) {
    assert_eq!(workbench.documents.position(7, 1).unwrap().0, 19);
    assert!(workbench.git_cursor_hunk(state).is_none());
    assert_eq!(
        frame.cursor.unwrap().1,
        assert_fold_marker(workbench, frame)
    );
    hit(frame, "pending");
    assert!(
        !frame
            .rows
            .iter()
            .any(|row| fixtures::row_text(row).contains("line 40"))
    );
}

#[test]
fn predicting_a_deletion_preserves_the_focused_side_and_open_fold_after_the_receipt() {
    for (right, succeeds) in [(true, false), (true, true), (false, true)] {
        let files = ["note.txt"];
        let (mut workbench, state, before) = open_unstaged_project(&files);
        let [read] = comparison_reads(&workbench).try_into().unwrap();
        let context = numbered_lines("context", 1..=12);
        let baseline = format!("{context}removed text\nlast line");
        let current = format!("{context}last line");
        publish_project_file(&mut workbench, &state, &read, 7, &baseline, &current);
        command(&mut workbench, &state, "git.diff.layout.split");
        let folded = project_frame_with_deletion(&mut workbench, &state, "removed text");
        mouse(&mut workbench, &state, &folded, MouseKind::Press, "+");
        let frame = workbench.render(&state, 100, 20).unwrap();
        let (x, row) = hit(&frame, "removed text");
        let column = if right { frame.width - 1 } else { x + 3 };
        for kind in [MouseKind::Press, MouseKind::Release] {
            workbench
                .mouse(
                    &MouseEvent { kind, column, row },
                    &state,
                    frame.width,
                    frame.height,
                )
                .unwrap();
        }
        let baseline_cursor = |workbench: &Workbench| {
            let (text, _) = workbench.active_git_baseline().unwrap();
            text.view(BASELINE_VIEW).cursor()
        };
        let cursor = baseline_cursor(&workbench);
        assert_eq!(cursor.0, 12);
        let check_frame = |workbench: &mut Workbench| {
            workbench.poll_syntax();
            let frame = workbench.render(&state, 100, 20).unwrap();
            assert_eq!(hit(&frame, "removed text").1, row);
            hit(&frame, "context 04");
            assert_eq!(baseline_cursor(workbench), cursor);
            span_at(&frame, x, row).style == "diff.deleted.staged"
        };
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
            panic!("the focused deletion should produce one stage request");
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !check_frame(&mut workbench) {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        if succeeds {
            let written = index_snapshot("note.txt", "written", &current);
            workbench
                .apply_document(
                    DocumentEvent::Staged {
                        buffer_id,
                        sequence,
                        version,
                        snapshot: written.clone(),
                        git_worktree: Ok(git_stage_update(
                            git_worktree_snapshot(&state, &files, &files, &[]),
                            Some(&before),
                        )),
                    },
                    &state,
                )
                .unwrap();
            let [staged] = comparison_reads(&workbench).try_into().unwrap();
            publish_index_blob(&mut workbench, &state, &staged, 9, &baseline, &written);
            assert!(check_frame(&mut workbench));
            assert_eq!(project_pane(&workbench).buffer_id, 7);
        } else {
            workbench
                .apply_document(
                    DocumentEvent::Failed {
                        buffer_id,
                        sequence,
                        error: zess_error::ErrorReport::message("index changed"),
                    },
                    &state,
                )
                .unwrap();
        }
        assert_eq!(check_frame(&mut workbench), succeeds);
        workbench.key("j", &state, 100).unwrap();
        assert_eq!(workbench.active_git_baseline().is_none(), right);
    }
}

#[test]
fn staging_and_unstaging_the_file_preserve_the_open_fold_and_worktree_cursor() {
    let (mut workbench, state) = open_project_diff_for(&["review.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let context = numbered_lines("context", 1..=18);
    let baseline = format!("old opening\n{context}old closing");
    let current = format!("new opening\n{context}new closing");
    publish_project_file(&mut workbench, &state, &read, 7, &baseline, &current);
    project_frame_with_deletion(&mut workbench, &state, "old opening");
    command(&mut workbench, &state, "focus-right");
    for key in ["z", "j", "z", "o"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let frame = workbench.render(&state, 100, 30).unwrap();
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "new closing",
    );
    let before = workbench.render(&state, 100, 30).unwrap();
    let row = hit(&before, "new closing").1;
    let context_row = hit(&before, "context 14").1;
    assert!(workbench.git_cursor_hunk(&state).is_some());
    let check_frame = |workbench: &mut Workbench| {
        workbench.poll_git_comparison();
        let frame = workbench.render(&state, 100, 30).unwrap();
        assert_eq!(hit(&frame, "new closing").1, row);
        assert_eq!(hit(&frame, "context 14").1, context_row);
        assert_eq!(frame.cursor.unwrap().1, row);
    };
    for side in [DiffSide::Staged, DiffSide::Unstaged] {
        let generation = sidebar_generation(&workbench);
        let files = ["review.txt"];
        let (staged, unstaged) = match side {
            DiffSide::Staged => (&files[..], &[][..]),
            DiffSide::Unstaged => (&[][..], &files[..]),
        };
        publish_project_sidebar(
            &mut workbench,
            &state,
            read.0,
            generation,
            git_worktree_snapshot(&state, &files, staged, unstaged),
            &files,
        );
        let [next] = comparison_reads(&workbench).try_into().unwrap();
        check_frame(&mut workbench);
        assert_eq!(next.2, DiffSide::Unstaged);
        if side == DiffSide::Staged {
            publish_comparison(
                &mut workbench,
                &state,
                &next,
                7,
                GitComparison::Unstaged {
                    target: next.3.clone(),
                    baseline: index_snapshot("review.txt", &"c".repeat(40), &current),
                },
            );
            check_frame(&mut workbench);
            let [staged] = comparison_reads(&workbench).try_into().unwrap();
            assert_eq!(staged.2, DiffSide::Staged);
            publish_comparison(
                &mut workbench,
                &state,
                &staged,
                8,
                GitComparison::Staged {
                    original_oid: "head".into(),
                    staged_oid: "c".repeat(40),
                    target: staged.3.clone(),
                    baseline: baseline.clone(),
                    patch_revision: None,
                    hunks: Vec::new(),
                },
            );
            workbench.documents.requests();
            check_frame(&mut workbench);
            assert!(workbench.git_cursor_hunk(&state).is_none());
            publish_project_snapshot(&mut workbench, &state, 8, side, &current);
        } else {
            publish_comparison(
                &mut workbench,
                &state,
                &next,
                7,
                GitComparison::Unstaged {
                    target: next.3.clone(),
                    baseline: index_snapshot("review.txt", &"b".repeat(40), &baseline),
                },
            );
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            check_frame(&mut workbench);
            if workbench.git_cursor_hunk(&state).is_some() {
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert_eq!(project_pane(&workbench).buffer_id, 7);
        assert_eq!(workbench.documents.position(7, 1).unwrap().0, 19);
    }
    assert!(matches!(
        workbench.retire_unused_git_documents(&state).as_slice(),
        [Effect::Command(CommandAction::ClosePageDocument {
            buffer_id: 8,
            force: false
        })]
    ));
}

#[test]
fn refreshing_the_index_keeps_the_previous_snapshot_until_the_replacement_loads() {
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
        &["note.txt"],
    );
    let first = request_explicit_index(&mut workbench, &state);
    show_project_file(&mut workbench, &state, &first, 8, "base\n", "first index\n");
    workbench.invalidate_git_sidebar_comparison(None);
    workbench.refresh_open_git_project(&state);
    let [next] = comparison_reads(&workbench).try_into().unwrap();
    publish_comparison(
        &mut workbench,
        &state,
        &next,
        9,
        GitComparison::Staged {
            original_oid: "head".into(),
            staged_oid: "a".repeat(40),
            target: next.3.clone(),
            baseline: "base\n".into(),
            patch_revision: None,
            hunks: Vec::new(),
        },
    );
    workbench.documents.requests();
    assert!(workbench.retire_unused_git_documents(&state).is_empty());
    workbench.poll_git_comparison();
    let waiting = workbench.render(&state, 100, 12).unwrap();
    let row = hit(&waiting, "first index").1;
    publish_project_snapshot(&mut workbench, &state, 9, DiffSide::Staged, "next index\n");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        workbench.poll_git_comparison();
        let frame = workbench.render(&state, 100, 12).unwrap();
        if project_pane(&workbench).buffer_id == 9 {
            assert_eq!(hit(&frame, "next index").1, row);
            break;
        }
        assert_eq!(hit(&frame, "first index").1, row);
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
}

#[test]
fn editing_a_project_diff_line_keeps_the_published_geometry_until_comparison_finishes() {
    use crate::workbench::git::CursorHunk;

    let (mut workbench, mut state) = show_folded_project_diff();
    command(&mut workbench, &state, "git.diff.layout.unified");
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
    assert!(workbench.selected_lines(&state).is_err());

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
    assert_eq!(
        workbench.selected_lines(&state).unwrap().code,
        "#new opening\n"
    );
}

#[test]
fn file_gutter_tracks_staged_rows_through_unsaved_edits_and_clears_them_on_commit() {
    let (mut workbench, state, pane) = workbench_with_a_modified_document();
    workbench.render(&state, 100, 18).unwrap();
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let head = "old\nother\ncontext\nremoved\nend\n";
    let index = "staged\nupdated\ncontext\nend\n";
    let mut baseline = index_snapshot(&read.3.path, "index", index);
    baseline.staged = Some(zess_git::StagedLines::compare(head, index));
    workbench
        .documents
        .edit(pane.buffer_id, pane.view_id, |text| {
            text.replace_line_range(
                pane.view_id,
                0..1,
                "prefix\nstaged\nchanged again\ncontext\nend\n".into(),
            )
        })
        .unwrap();
    publish_comparison(
        &mut workbench,
        &state,
        &read,
        pane.buffer_id,
        GitComparison::Unstaged {
            target: read.3.clone(),
            baseline: baseline.clone(),
        },
    );
    wait_for_file_gutter(&mut workbench, &state, pane);
    let marks = |workbench: &mut Workbench| {
        let frame = workbench.render(&state, 100, 18).unwrap();
        ["prefix", "staged", "changed again", "context", "end"]
            .map(|text| span_at(&frame, 0, hit(&frame, text).1).style.clone())
    };
    assert_eq!(
        marks(&mut workbench),
        [
            "diff.added.gutter",
            "diff.added.gutter.staged",
            "diff.added.gutter",
            "linenr",
            "diff.deleted.gutter.staged",
        ]
    );

    workbench.refresh_git_gutter();
    let [next] = comparison_reads(&workbench).try_into().unwrap();
    baseline.staged = Some(zess_git::StagedLines::compare(index, index));
    publish_comparison(
        &mut workbench,
        &state,
        &next,
        pane.buffer_id,
        GitComparison::Unstaged {
            target: next.3.clone(),
            baseline,
        },
    );
    assert_eq!(
        marks(&mut workbench),
        [
            "diff.added.gutter",
            "linenr",
            "diff.added.gutter",
            "linenr",
            "linenr",
        ]
    );
}

#[test]
fn replacing_the_index_keeps_each_staged_mark_with_its_own_worktree_comparison() {
    let (mut workbench, state, pane) = workbench_with_a_modified_document();
    workbench.render(&state, 100, 18).unwrap();
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let mut baseline = index_snapshot(&read.3.path, "initial", "worktree\n");
    baseline.staged = Some(zess_git::StagedLines::compare("old\n", &baseline.text));
    publish_comparison(
        &mut workbench,
        &state,
        &read,
        pane.buffer_id,
        GitComparison::Unstaged {
            target: read.3.clone(),
            baseline,
        },
    );
    wait_for_file_gutter(&mut workbench, &state, pane);
    let mut unstage = index_snapshot(&read.3.path, "unstaged", "old\n");
    unstage.staged = Some(zess_git::StagedLines::compare("old\n", "old\n"));
    workbench.publish_git_worktree(
        &state.workspace_root,
        pane.buffer_id,
        &read.3.path,
        &unstage,
    );
    let frame = workbench.render(&state, 100, 18).unwrap();
    let (_, row) = hit(&frame, "worktree");
    assert_eq!(span_at(&frame, 0, row).style, "diff.added.gutter.staged");
    wait_for_file_gutter(&mut workbench, &state, pane);
    let frame = workbench.render(&state, 100, 18).unwrap();
    assert_eq!(span_at(&frame, 0, row).style, "diff.added.gutter");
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
    wait_for_file_gutter(&mut workbench, &state, pane);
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
    wait_for_file_gutter(&mut workbench, &state, pane);
    command(&mut workbench, &state, "diff.apply-selection");
    let requests = workbench.documents.requests();
    assert!(matches!(
        requests.as_slice(),
        [DocumentRequest::Stage { buffer_id, request, .. }]
            if (*buffer_id, &request.index) == (pane.buffer_id, &fresh_baseline.index)
    ));
}

#[test]
fn staging_the_remaining_replacement_externally_preserves_the_post_stage_cursor() {
    let files = ["alpha.txt"];
    let (mut workbench, state, before) = open_unstaged_project(&files);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let context = numbered_lines("common", 1..=10);
    let baseline =
        format!("header\nremoved one\nremoved two\n{context}old one\nold two\nafter\ntail\n");
    let index = format!("header\n{context}old one\nold two\nafter\ntail\n");
    let current = format!("header\n{context}new one\nnew two\nafter\ntail\n");
    publish_project_file(&mut workbench, &state, &read, 7, &baseline, &current);
    command(&mut workbench, &state, "git.diff.layout.split");
    project_frame_with_deletion(&mut workbench, &state, "removed one");
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    workbench.key("j", &state, 100).unwrap();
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
        panic!("the selected deletion should produce one stage request");
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        workbench.poll_syntax();
        let frame = workbench.render(&state, 100, 20).unwrap();
        let (x, y) = hit(&frame, "removed one");
        if span_at(&frame, x + 1, y).style == "diff.deleted.staged" {
            break;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    let written = index_snapshot("alpha.txt", "written", &index);
    workbench
        .apply_document(
            DocumentEvent::Staged {
                buffer_id,
                sequence,
                version,
                snapshot: written.clone(),
                git_worktree: Ok(git_stage_update(
                    git_worktree_snapshot(&state, &files, &files, &files),
                    Some(&before),
                )),
            },
            &state,
        )
        .unwrap();
    let [staged] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(staged.2, DiffSide::Staged);
    publish_index_blob(&mut workbench, &state, &staged, 9, &baseline, &written);
    let target_row = loop {
        workbench.poll_syntax();
        let frame = workbench.render(&state, 100, 9).unwrap();
        if workbench.documents.position(7, 1) == Some((11, 0))
            && workbench.active_git_baseline().is_none()
        {
            let row = hit(&frame, "new one").1;
            assert_eq!(frame.cursor.unwrap().1, row);
            assert_eq!(hit(&frame, "tail").1, row + 3);
            break row;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    };
    let lines = workbench.publish_git_worktree(
        &state.workspace_root,
        7,
        "alpha.txt",
        &index_snapshot("alpha.txt", "external", &current),
    );
    lines.set_changes(workbench.documents.text(7).unwrap(), Vec::new());
    workbench.poll_git_comparison();
    let generation = sidebar_generation(&workbench);
    publish_project_sidebar(
        &mut workbench,
        &state,
        read.0,
        generation,
        git_worktree_snapshot(&state, &files, &files, &[]),
        &files,
    );
    let [live] = comparison_reads(&workbench).try_into().unwrap();
    let next = publish_staged_worktree(&mut workbench, &state, &live, 7, &current);
    publish_project_file(&mut workbench, &state, &next, 10, &baseline, &current);
    while workbench.git_cursor_hunk(&state).is_none() {
        workbench.poll_syntax();
        workbench.render(&state, 100, 9).unwrap();
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert!(workbench.active_git_baseline().is_none());
    assert_eq!(workbench.documents.position(7, 1), Some((11, 0)));
    let refreshed = workbench.render(&state, 100, 9).unwrap();
    assert_eq!(hit(&refreshed, "new one").1, target_row);
}

#[test]
fn staging_the_first_line_externally_preserves_the_cursor_and_vertical_column() {
    let files = ["alpha.txt"];
    let state = SessionSnapshot::default();
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    text_bindings(&mut workbench);
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    let baseline = "before\ncontext\nold ending\n";
    let index = "before\ncontext\nnew ending\n";
    let current = "new\ncontext\nnew ending\n";
    publish_project_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        git_worktree_snapshot(&state, &files, &files, &files),
        &[],
    );
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(&mut workbench, &state, &read, 7, index, current);
    workbench.render(&state, 100, 20).unwrap();
    let [staged] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(&mut workbench, &state, &staged, 9, baseline, index);
    command(&mut workbench, &state, "git.diff.layout.split");
    project_frame_with_deletion(&mut workbench, &state, "old ending");
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    for key in ["j", "l", "l", "l", "l", "l", "k"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert_eq!(workbench.documents.position(7, 1), Some((0, 3)));

    let generation = sidebar_generation(&workbench);
    publish_project_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        git_worktree_snapshot(&state, &files, &files, &[]),
        &files,
    );
    let [live] = comparison_reads(&workbench).try_into().unwrap();
    let next = publish_staged_worktree(&mut workbench, &state, &live, 7, current);
    publish_project_file(&mut workbench, &state, &next, 10, baseline, current);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while workbench.git_cursor_hunk(&state).is_none() {
        workbench.poll_syntax();
        workbench.render(&state, 100, 20).unwrap();
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert_eq!(workbench.documents.position(7, 1), Some((0, 3)));
    workbench.key("j", &state, 100).unwrap();
    assert_eq!(workbench.documents.position(7, 1), Some((1, 5)));
}

#[test]
fn deleting_a_project_diff_line_keeps_the_folded_view_until_the_new_comparison_arrives() {
    for layout in ["git.diff.layout.unified", "git.diff.layout.split"] {
        let (mut workbench, state) = show_folded_project_diff();
        command(&mut workbench, &state, layout);
        let before = workbench.render(&state, 100, 12).unwrap();
        hit(&before, "new opening");
        let fold = assert_fold_marker(&workbench, &before);

        command(&mut workbench, &state, "select-lines");
        command(&mut workbench, &state, "delete");
        let text = workbench.documents.text(7).unwrap();
        assert!(text.text().starts_with("new line\n"));

        let waiting = workbench.render(&state, 100, 12).unwrap();
        assert_eq!(hit(&waiting, "old opening"), hit(&before, "old opening"));
        assert_eq!(assert_fold_marker(&workbench, &waiting), fold);
        assert_eq!(waiting.cursor, before.cursor);
        mouse(
            &mut workbench,
            &state,
            &waiting,
            MouseKind::Press,
            "context 03",
        );
        assert_eq!(workbench.documents.position(7, 1), Some((0, 0)));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            workbench.poll_git_comparison();
            let frame = workbench.render(&state, 100, 12).unwrap();
            if hit(&frame, "new line").1 == hit(&before, "new opening").1 {
                assert_eq!(assert_fold_marker(&workbench, &frame) + 1, fold);
                break;
            }
            assert_eq!(hit(&frame, "old opening"), hit(&before, "old opening"));
            assert_eq!(assert_fold_marker(&workbench, &frame), fold);
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
    }
}

#[test]
fn staging_on_disk_during_a_line_deletion_retains_the_visible_worktree_comparison() {
    let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let index = "old opening\ncontext\n";
    let current = "new opening\ncontext\n";
    publish_project_file(&mut workbench, &state, &read, 7, index, current);
    let before = project_frame_with_deletion(&mut workbench, &state, "old opening");
    mouse(
        &mut workbench,
        &state,
        &before,
        MouseKind::Press,
        "new opening",
    );
    command(&mut workbench, &state, "select-lines");
    command(&mut workbench, &state, "delete");
    let generation = sidebar_generation(&workbench);
    publish_sidebar(
        &mut workbench,
        &state,
        read.0,
        generation,
        DiffSide::Staged,
        &["note.txt"],
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while !workbench.poll_git_comparison() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    let waiting = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&waiting, "old opening"), hit(&before, "old opening"));
    assert_eq!(hit(&waiting, "new opening"), hit(&before, "new opening"));

    let [staged] = comparison_reads(&workbench).try_into().unwrap();
    workbench.publish_git_worktree(
        &state.workspace_root,
        7,
        "note.txt",
        &index_snapshot("note.txt", &"a".repeat(40), current),
    );
    assert_eq!(staged.2, DiffSide::Staged);
    publish_project_file(
        &mut workbench,
        &state,
        &staged,
        9,
        "head opening\ncontext\n",
        current,
    );
    let updated = project_frame_with_deletion(&mut workbench, &state, "head opening");
    hit(&updated, "context");
}

fn wait_for_diff_text(
    workbench: &mut Workbench,
    state: &SessionSnapshot,
    marker: &str,
    visible: bool,
) -> Frame {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        workbench.poll_syntax();
        let frame = workbench.render(state, 100, 60).unwrap();
        let found = frame.rows.iter().any(|row| {
            row.spans
                .iter()
                .map(|span| span.text.as_str())
                .collect::<String>()
                .contains(marker)
        });
        if found == visible {
            return frame;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{marker} visible = {visible}"
        );
        std::thread::yield_now();
    }
}

#[test]
fn removing_an_entire_hunk_keeps_the_edit_in_context_and_distant_changes_in_view() {
    for (layout, last_context) in [
        ("git.diff.layout.split", 58),
        ("git.diff.layout.unified", 58),
        ("git.diff.layout.split", 22),
    ] {
        let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
        let [read] = comparison_reads(&workbench).try_into().unwrap();
        let first = numbered_lines("line", 1..=20);
        let middle = numbered_lines("line", 21..=last_context);
        let index = format!("{first}{middle}old end");
        let current = format!("{first}inserted\n{middle}new end");
        publish_project_file(&mut workbench, &state, &read, 7, &index, &current);
        command(&mut workbench, &state, layout);
        let before = project_frame_with_deletion_at_height(&mut workbench, &state, "old end", 60);
        mouse(
            &mut workbench,
            &state,
            &before,
            MouseKind::Press,
            "inserted",
        );
        let selected = workbench.render(&state, 100, 60).unwrap();
        assert_eq!(selected.cursor.unwrap().1, hit(&before, "inserted").1);
        command(&mut workbench, &state, "select-lines");
        command(&mut workbench, &state, "delete");
        assert_eq!(
            workbench.documents.text(7).unwrap().text(),
            format!("{first}{middle}new end")
        );

        let frame = wait_for_diff_text(&mut workbench, &state, "inserted", false);
        assert_eq!(hit(&frame, "line 21").1, hit(&before, "inserted").1);
        assert_eq!(frame.cursor.unwrap().1, hit(&frame, "line 21").1);
        hit(&frame, "line 18");
        if last_context == 58 {
            hit(&frame, "line 24");
            assert_eq!(hit(&frame, "line 56").1, hit(&frame, "line 24").1 + 2);
        }
        hit(&frame, "old end");

        command(&mut workbench, &state, "select-lines");
        let effects = command(&mut workbench, &state, "yank-to-clipboard");
        assert!(effects.iter().any(|effect| matches!(effect,
            Effect::ClipboardWrite {primary: false, text} if text == "line 21\n"
        )));
    }
}

#[test]
fn deleting_the_last_two_additions_keeps_the_context_of_each_cursor_separate() {
    let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let first = numbered_lines("line", 1..=20);
    let middle = numbered_lines("line", 21..=58);
    let last = numbered_lines("line", 59..=85);
    let index = format!("{first}{middle}{last}");
    let current = format!("{first}added one\n{middle}added two\n{last}");
    publish_project_file(&mut workbench, &state, &read, 7, &index, &current);
    let before = wait_for_diff_text(&mut workbench, &state, "added two", true);
    hit(&before, "added one");
    command(&mut workbench, &state, "focus-right");
    let cursors = [20, 59].map(|row| zess_text::Cursor {
        row,
        anchor_row: row,
        column: 0,
        anchor_column: 0,
    });
    workbench
        .documents
        .text_mut(7)
        .unwrap()
        .set_selections(1, &cursors, 0);

    let selected = workbench.render(&state, 100, 60).unwrap();
    assert_eq!(selected.cursor.unwrap().1, hit(&before, "added one").1);
    command(&mut workbench, &state, "select-lines");
    command(&mut workbench, &state, "delete");
    assert_eq!(workbench.documents.text(7).unwrap().text(), index);

    let frame = wait_for_diff_text(&mut workbench, &state, "added one", false);
    assert_eq!(hit(&frame, "line 56").1, hit(&frame, "line 24").1 + 2);
    hit(&frame, "line 21");
    hit(&frame, "line 59");
}

#[test]
fn jumping_to_another_file_while_a_deletion_is_pending_updates_the_visible_stage_target() {
    let (mut workbench, state) = open_two_file_project_diff();
    command(&mut workbench, &state, "git.diff.layout.split");
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    let before = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(before.cursor, Some(hit(&before, "alpha live")));
    hit(&before, "beta live");
    command(&mut workbench, &state, "select-lines");
    command(&mut workbench, &state, "delete");
    assert_eq!(workbench.documents.text(7).unwrap().text(), "");
    workbench.render(&state, 100, 12).unwrap();

    command(&mut workbench, &state, HunkMotion::Last.id());
    assert_eq!(project_pane(&workbench).buffer_id, 8);
    let after = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(after.cursor, Some(hit(&after, "beta live")));
    command(&mut workbench, &state, "git.diff.stage-hunk");
    let staged: Vec<_> = workbench
        .documents
        .requests()
        .into_iter()
        .filter_map(|request| {
            if let DocumentRequest::Stage { buffer_id, .. } = request {
                Some(buffer_id)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(staged, [8]);
}

#[test]
fn resizing_a_pending_section_keeps_the_next_file_interactive() {
    let (mut workbench, mut state) = open_project_diff_for(&["alpha.txt", "beta.txt"]);
    let [alpha] = comparison_reads(&workbench).try_into().unwrap();
    let long = format!("start {} last\ncontext\n", "a".repeat(106));
    publish_project_file(&mut workbench, &state, &alpha, 7, "base\ncontext\n", &long);
    project_frame_with_deletion(&mut workbench, &state, "base");
    let [beta] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(&mut workbench, &state, &beta, 8, "old beta", "new beta");
    let before = project_frame_with_deletion(&mut workbench, &state, "old beta");
    assert!(hit(&before, "last").1 > hit(&before, "start").1);
    for kind in [MouseKind::Press, MouseKind::Release] {
        mouse(&mut workbench, &state, &before, kind, "start");
    }
    command(&mut workbench, &state, "select-lines");
    command(&mut workbench, &state, "delete");
    assert_eq!(workbench.documents.text(7).unwrap().text(), "context\n");
    assert!(workbench.git_cursor_hunk(&state).is_none());
    assert!(
        workbench
            .native("git.diff.stage-hunk", Value::Null, &state, &mut Vec::new())
            .is_err()
    );

    let wide = workbench.render(&state, 400, 12).unwrap();
    assert_eq!(hit(&wide, "last").1, hit(&wide, "base").1);
    assert!(hit(&wide, "new beta").1 < hit(&before, "new beta").1);
    state.editor_options.scroll_lines = 1;
    mouse(
        &mut workbench,
        &state,
        &wide,
        MouseKind::ScrollDown,
        "start",
    );
    let scrolled = workbench.render(&state, 400, 12).unwrap();
    assert_eq!(hit(&scrolled, "new beta").1 + 1, hit(&wide, "new beta").1);
    mouse(
        &mut workbench,
        &state,
        &scrolled,
        MouseKind::Press,
        "new beta",
    );
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 8);
    let frame = workbench.render(&state, 400, 12).unwrap();
    assert_eq!(frame.cursor, Some(hit(&frame, "new beta")));
    command(&mut workbench, &state, "git.diff.stage-hunk");
    let requests = workbench.documents.requests();
    assert!(
        matches!(requests.as_slice(),
            [DocumentRequest::Edit { buffer_id: 7, .. }, DocumentRequest::Stage { buffer_id: 8, request, .. }] if request.changes == [zess_git::LineChange { original: 0..1, modified: 0..1 }]
        ),
        "{requests:?}"
    );
}

#[test]
fn shifting_lines_without_changing_the_count_keeps_the_previous_project_rows() {
    let (mut workbench, mut state) = open_project_diff_for(&["note.txt"]);
    state.buffers.push(editable_worktree_summary());
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "original\nsecond\nthird\n",
        "first\nsecond\nthird\n",
    );
    command(&mut workbench, &state, "git.diff.layout.unified");
    let before = project_frame_with_deletion(&mut workbench, &state, "original");
    mouse(&mut workbench, &state, &before, MouseKind::Press, "first");
    mouse(&mut workbench, &state, &before, MouseKind::Release, "first");
    assert!(workbench.format_source(&state).is_some());
    assert!(workbench.code_action_target(&state).is_some());
    workbench
        .apply_document(
            DocumentEvent::Snapshot(DocumentSnapshot {
                buffer_id: 7,
                version: 2,
                modified: false,
                readonly: false,
                language: None,
                path: None,
                text: "second\nthird\nfourth\n".into(),
                history: zess_protocol::document::DocumentHistory::default(),
            }),
            &state,
        )
        .unwrap();
    assert_eq!(
        workbench.documents.text(7).unwrap().text(),
        "second\nthird\nfourth\n"
    );
    let waiting = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&waiting, "first"), hit(&before, "first"));
    assert!(workbench.format_source(&state).is_none());
    assert!(workbench.code_action_target(&state).is_none());
    let position = workbench.documents.position(7, 1);
    mouse(&mut workbench, &state, &waiting, MouseKind::Press, "third");
    assert_eq!(workbench.documents.position(7, 1), position);
    let ready = wait_for_diff_text(&mut workbench, &state, "fourth", true);
    assert!(hit(&ready, "second").1 < hit(&ready, "third").1);
    assert!(workbench.format_source(&state).is_some());
    assert!(workbench.code_action_target(&state).is_some());
}

#[test]
fn inserting_a_newline_preserves_the_last_displayed_inline_edit_until_refresh() {
    for layout in ["git.diff.layout.unified", "git.diff.layout.split"] {
        let (mut workbench, state) = show_folded_project_diff();
        command(&mut workbench, &state, layout);
        modal_diff_bindings(&mut workbench);
        workbench.render(&state, 100, 12).unwrap();
        for key in ["i", "x"] {
            workbench.key(key, &state, 100).unwrap();
        }
        let edited = workbench.render(&state, 100, 12).unwrap();
        hit(&edited, "xnew opening");
        assert!(edited.cursor.is_some());
        assert!(workbench.git_cursor_hunk(&state).is_none());
        command(&mut workbench, &state, "insert-newline");
        assert!(
            workbench
                .documents
                .text(7)
                .unwrap()
                .text()
                .starts_with("x\nnew opening")
        );
        let waiting = workbench.render(&state, 100, 12).unwrap();
        assert_eq!(hit(&waiting, "xnew opening"), hit(&edited, "xnew opening"));
        assert_eq!(waiting.cursor, edited.cursor);
        assert!(workbench.git_cursor_hunk(&state).is_none());
        for name in ["copy-word", "copy-symbol-name", "copy-long-word"] {
            let effects = command(&mut workbench, &state, name);
            assert!(effects.iter().any(|effect| matches!(effect,
                Effect::ClipboardWrite { primary: false, text } if text == "xnew"
            )));
        }
    }
}
