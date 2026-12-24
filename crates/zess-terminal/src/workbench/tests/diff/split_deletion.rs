use super::*;

fn split() -> (Workbench, SessionSnapshot, Frame) {
    let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "previous\npadding\nfirst\nx\nremoved Ω\nlast line",
        "current\nfirst\nlast line",
    );
    command(&mut workbench, &state, "git.diff.layout.split");
    let frame = project_frame_with_deletion(&mut workbench, &state, "removed Ω");
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "current");
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Release,
        "current",
    );
    (workbench, state, frame)
}

#[test]
fn vertical_motion_skips_replacement_padding_and_returns_to_the_current_column() {
    let (mut workbench, state, _) = split();
    let pane = workbench.active_pane().unwrap();
    for _ in 0..3 {
        workbench.key("l", &state, 100).unwrap();
    }
    command(&mut workbench, &state, "count-2");
    for (key, baseline, position) in [
        ("j", true, (3, 1)),
        ("Down", true, (4, 3)),
        ("j", false, (2, 3)),
        ("k", true, (4, 3)),
        ("Up", true, (3, 1)),
        ("k", false, (1, 3)),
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
}

#[test]
fn clicking_the_blank_half_of_a_deletion_visits_the_original_line() {
    let (mut workbench, state, frame) = split();
    let (column, _) = hit(&frame, "current");
    let (_, row) = hit(&frame, "removed Ω");
    let (_, padding) = hit(&frame, "padding");
    assert_ne!(span_at(&frame, column, padding).style, "diff.deleted");
    // The right gutter contains the change marker, gap, one digit and a space.
    for x in column - 4..frame.width {
        let span = span_at(&frame, x, row);
        assert_eq!(span.style, "diff.deleted");
        assert!(span.text.trim().is_empty());
    }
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
    let (text, _) = workbench.active_git_baseline().unwrap();
    assert_eq!(text.view(BASELINE_VIEW).cursor(), (4, 0));
    workbench.key("j", &state, 100).unwrap();
    assert!(workbench.active_git_baseline().is_none());

    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "removed Ω",
    );
    workbench.key("j", &state, 100).unwrap();
    let (text, _) = workbench.active_git_baseline().unwrap();
    assert_eq!(text.view(BASELINE_VIEW).cursor(), (5, 0));
}

#[test]
fn a_selection_from_the_current_side_copies_only_current_text_and_pure_deletions() {
    let (mut workbench, state, _) = split();
    for key in ["v", "j", "j", "j", "j"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let effects = command(&mut workbench, &state, "yank-to-clipboard");
    assert!(effects.iter().any(|effect| matches!(effect,
        Effect::ClipboardWrite { primary: false, text } if text == "current\nfirst\nx\nremoved Ω\nl"
    )));
}

#[test]
fn current_selection_skips_padding_between_two_rewritten_lines() {
    let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "first(old)\npadding\nsecond(old)\n",
        "first(new)\nsecond(new)\nextra\n",
    );
    let frame = project_frame_with_deletion(&mut workbench, &state, "padding");
    let (column, start) = hit(&frame, "first(new)");
    assert_eq!(hit(&frame, "padding").1, start + 1);
    assert_eq!(hit(&frame, "second(old)").1, start + 2);
    assert_eq!(hit(&frame, "second(new)").1, start + 2);
    assert_eq!(hit(&frame, "extra").1, start + 3);
    assert_ne!(span_at(&frame, column, start + 1).style, "diff.deleted");

    for kind in [MouseKind::Press, MouseKind::Release] {
        mouse(&mut workbench, &state, &frame, kind, "first(new)");
    }
    for key in ["v", "j"] {
        workbench.key(key, &state, frame.width).unwrap();
    }
    let effects = command(&mut workbench, &state, "yank-to-clipboard");
    assert!(effects.iter().any(|effect| matches!(effect,
        Effect::ClipboardWrite { primary: false, text } if text == "first(new)\ns"
    )));
}

#[test]
fn counted_motion_crosses_a_closed_fold_and_lands_on_the_deletion() {
    let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let context = numbered_lines("context", 1..=18);
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        &format!("before\n{context}removed\nlast"),
        &format!("after\n{context}last"),
    );
    command(&mut workbench, &state, "git.diff.layout.split");
    let frame = project_frame_with_deletion_at_height(&mut workbench, &state, "removed", 20);
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "after");
    command(&mut workbench, &state, "count-7");
    workbench.key("j", &state, 100).unwrap();
    let (text, _) = workbench.active_git_baseline().unwrap();
    assert_eq!(text.view(BASELINE_VIEW).cursor(), (19, 0));
    let frame = workbench.render(&state, 100, 20).unwrap();
    assert_fold_marker(&workbench, &frame);
}

#[test]
fn a_split_and_a_restored_view_follow_the_current_side_between_two_deletions() {
    let (mut workbench, mut state) = open_project_diff_for(&["note.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let baseline = "start\nfirst deletion\nshared\nbefore\ncontext\nsecond deletion\nend";
    let current = "start\nshared\nafter\ncontext\nend";
    publish_project_file(&mut workbench, &state, &read, 7, baseline, current);
    command(&mut workbench, &state, "git.diff.layout.split");
    project_frame_with_deletion(&mut workbench, &state, "second deletion");
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    for key in ["j", "v", "j", "j", "j", "j"] {
        workbench.key(key, &state, 100).unwrap();
    }

    state.buffers.push(zess_protocol::BufferSummary {
        id: 7,
        kind: BufferKind::Text { path: None },
        modified: false,
        deleted: false,
        definition_supported: false,
        diagnostics: None,
    });
    let saved = serde_json::to_vec(&ClientMessage::SaveWorkspaceView {
        view: workbench.workspace_view(&state),
    })
    .unwrap();

    let check = |workbench: &mut Workbench| {
        let (text, pane) = workbench.active_git_baseline().unwrap();
        assert_eq!(text.view(BASELINE_VIEW).cursor(), (5, 0));
        let effects = command(workbench, &state, "yank-to-clipboard");
        assert!(effects.iter().any(|effect| matches!(effect,
            Effect::ClipboardWrite { primary: false, text } if text == "first deletion\nshared\nafter\ncontext\ns"
        )));
        workbench.key("j", &state, 100).unwrap();
        assert!(workbench.active_git_baseline().is_none());
        assert_eq!(workbench.documents.position(7, pane.view_id), Some((4, 0)));
    };

    let original = workbench.active_pane().unwrap();
    command(&mut workbench, &state, "vsplit");
    assert_ne!(workbench.active_pane().unwrap().view_id, original.view_id);
    check(&mut workbench);

    let ClientMessage::SaveWorkspaceView { view } = serde_json::from_slice(&saved).unwrap() else {
        panic!("the saved message should contain the workspace view");
    };
    let mut restored = Workbench::default();
    text_bindings(&mut restored);
    restored.restore(&view, &state).unwrap();
    let subscription = restored.git.as_ref().unwrap().pages.subscription().unwrap();
    let generation = sidebar_generation(&restored);
    let files = ["note.txt"];
    publish_project_sidebar(
        &mut restored,
        &state,
        subscription,
        generation,
        git_worktree_snapshot(&state, &files, &files, &files),
        &[],
    );
    let [read] = comparison_reads(&restored).try_into().unwrap();
    let index = "start\nshared\nbefore\ncontext\nend";
    publish_project_file(&mut restored, &state, &read, 7, index, current);
    project_frame_with_deletion(&mut restored, &state, "before");
    let mut effects = Vec::new();
    assert!(
        restored
            .native("yank-to-clipboard", Value::Null, &state, &mut effects)
            .is_err()
    );
    assert!(effects.is_empty());
    let [staged] = comparison_reads(&restored).try_into().unwrap();
    publish_project_file(&mut restored, &state, &staged, 9, baseline, index);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while restored.active_git_baseline().is_none() {
        restored.poll_git_comparison();
        restored.render(&state, 100, 20).unwrap();
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    check(&mut restored);
}
