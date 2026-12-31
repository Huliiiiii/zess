use super::*;

#[test]
fn a_pending_hunk_jump_returns_to_the_original_file_and_baseline_column() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt", "beta.txt"]);
    let [alpha] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &alpha,
        7,
        "header\nremoved text\nlast\n",
        "header\nlast\n",
    );
    let frame = project_frame_with_deletion(&mut workbench, &state, "removed text");
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "text");
    command(&mut workbench, &state, HunkMotion::Next.id());
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 7);

    let [beta] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &beta,
        8,
        "header\n",
        "header\nadded\n",
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while workbench.active_pane().unwrap().buffer_id != 8 {
        workbench.poll_git_comparison();
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    let before = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(before.cursor, Some(hit(&before, "added")));
    let first_file = hit(&before, "removed text");
    command(&mut workbench, &state, "jump-backward");
    let frame = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(frame.cursor, Some(hit(&frame, "text")));
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:alpha.txt")
    );
    command(&mut workbench, &state, "jump-forward");
    let frame = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(frame.cursor, before.cursor);
    assert_eq!(hit(&frame, "removed text"), first_file);
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:beta.txt")
    );
}

#[test]
fn staging_skips_staged_hunks_while_manual_hunk_motion_still_visits_them() {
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
    let [live] = comparison_reads(&workbench).try_into().unwrap();
    let read = publish_staged_worktree(
        &mut workbench,
        &state,
        &live,
        7,
        "new first\ncontext\nnew second\n",
    );
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        9,
        "first\ncontext\nsecond\n",
        "new first\ncontext\nnew second\n",
    );
    project_frame_with_deletion(&mut workbench, &state, "first");
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    let position = workbench.documents.position(7, 1);
    command(&mut workbench, &state, "git.diff.stage-hunk");
    assert_eq!(workbench.documents.position(7, 1), position);
    command(&mut workbench, &state, HunkMotion::Next.id());
    command(&mut workbench, &state, "move-right");
    assert_eq!(workbench.documents.position(7, 1), Some((2, 1)));
}

fn select_file_deletion(
    workbench: &mut Workbench,
    state: &mut SessionSnapshot,
    pane: DocumentPane,
) {
    state.editor_options.mouse = true;
    command(workbench, state, "git.diff");
    let [read] = comparison_reads(workbench).try_into().unwrap();
    publish_comparison(
        workbench,
        state,
        &read,
        pane.buffer_id,
        GitComparison::Unstaged {
            target: read.3.clone(),
            baseline: index_snapshot("note.txt", "index", "old text\n"),
        },
    );
    let frame = project_frame_with_deletion(workbench, state, "old text");
    mouse(workbench, state, &frame, MouseKind::Press, "text");
}

#[test]
fn jumping_to_text_on_the_same_layer_leaves_the_file_diff_and_can_return() {
    let (mut workbench, mut state, pane) = workbench_with_a_modified_document();
    command(&mut workbench, &state, "goto-file-end");
    select_file_deletion(&mut workbench, &mut state, pane);
    command(&mut workbench, &state, "jump-backward");
    assert!(!workbench.active_git_comparison());
    assert_eq!(
        workbench.documents.position(pane.buffer_id, pane.view_id),
        Some((0, 0))
    );
    command(&mut workbench, &state, "jump-forward");
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_comparison(
        &mut workbench,
        &state,
        &read,
        pane.buffer_id,
        GitComparison::Unstaged {
            target: read.3.clone(),
            baseline: index_snapshot("note.txt", "index", "old text\n"),
        },
    );
    let frame = project_frame_with_deletion(&mut workbench, &state, "old text");
    assert_eq!(frame.cursor, Some(hit(&frame, "text")));
}

fn visit_source_from_file_diff() -> (Workbench, SessionSnapshot, DocumentPane) {
    let (mut workbench, mut state, pane) = workbench_with_a_modified_document();
    select_file_deletion(&mut workbench, &mut state, pane);
    let effects = command(&mut workbench, &state, "preview.open-source");
    let Some(Effect::DocumentJump {
        source,
        action: CommandAction::OpenComparisonSource { .. },
    }) = effects.into_iter().next()
    else {
        panic!("opening a comparison source should request a document location");
    };
    workbench
        .document_location_opened(source, pane.buffer_id, Some(0), 1, &state)
        .unwrap();
    assert!(!workbench.active_git_comparison());
    (workbench, state, pane)
}

#[test]
fn returning_from_source_waits_for_the_original_file_comparison() {
    let (mut workbench, state, pane) = visit_source_from_file_diff();
    command(&mut workbench, &state, "jump-backward");
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(read.2, DiffSide::Unstaged);
    assert_eq!(read.3.path, "note.txt");
    assert!(!workbench.active_git_comparison());
    publish_comparison(
        &mut workbench,
        &state,
        &read,
        pane.buffer_id,
        GitComparison::Unstaged {
            target: read.3.clone(),
            baseline: index_snapshot("note.txt", "index", "old text\n"),
        },
    );
    let frame = project_frame_with_deletion(&mut workbench, &state, "old text");
    assert_eq!(frame.cursor, Some(hit(&frame, "text")));
    command(&mut workbench, &state, "jump-forward");
    assert!(!workbench.active_git_comparison());
    assert_eq!(
        workbench.documents.position(pane.buffer_id, pane.view_id),
        Some((0, 0))
    );
}

#[test]
fn a_different_comparison_cannot_replace_the_source_on_jump_back() {
    let (mut workbench, state, pane) = visit_source_from_file_diff();
    let source = workbench.stack_top(pane.view_id);
    command(&mut workbench, &state, "jump-backward");
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_comparison(
        &mut workbench,
        &state,
        &read,
        pane.buffer_id,
        GitComparison::Unstaged {
            target: DiffTarget {
                path: "another.txt".into(),
                original_path: None,
            },
            baseline: index_snapshot("another.txt", "index", "other\n"),
        },
    );
    assert_eq!(workbench.stack_top(pane.view_id), source);
    assert!(!workbench.active_git_comparison());
    assert_eq!(
        workbench.documents.position(pane.buffer_id, pane.view_id),
        Some((0, 0))
    );
}

#[test]
fn opening_project_source_and_jumping_back_restores_the_deleted_line() {
    let (mut workbench, mut state) = show_folded_project_diff();
    state.buffers.push(zess_protocol::BufferSummary {
        id: 7,
        kind: BufferKind::Text {
            path: Some("review.txt".into()),
        },
        modified: false,
        deleted: false,
        language: zess_protocol::LanguageCapabilities::default(),
        diagnostics: None,
    });
    let frame = workbench.render(&state, 100, 12).unwrap();
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "old opening",
    );
    let cursor = workbench.render(&state, 100, 12).unwrap().cursor;
    assert!(workbench.active_git_baseline().is_some());
    let effects = command(&mut workbench, &state, "preview.open-source");
    let Some(Effect::DocumentJump {
        source,
        action: CommandAction::OpenComparisonSource { .. },
    }) = effects.into_iter().next()
    else {
        panic!("the project diff should request a document location");
    };
    let view = source.pane.view_id;
    workbench
        .document_location_opened(source, 7, Some(0), 1, &state)
        .unwrap();
    assert!(!workbench.active_git_project());
    command(&mut workbench, &state, "jump-backward");
    assert!(workbench.active_git_baseline().is_some());
    assert_eq!(workbench.render(&state, 100, 12).unwrap().cursor, cursor);
    command(&mut workbench, &state, "jump-forward");
    assert!(!workbench.active_git_project());
    assert_eq!(workbench.documents.position(7, view), Some((0, 0)));
}
