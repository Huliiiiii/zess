use super::*;
use zess_plugin::review::{IndexRepresentation, ReviewQuote, ReviewSource};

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
    let (mut workbench, mut state, _) = split();
    state.text_options = serde_json::json!({"line-number": {"normal": "relative"}});
    let frame = workbench.render(&state, 100, 12).unwrap();
    let (column, row) = hit(&frame, "removed Ω");
    assert_eq!(span_at(&frame, column - 2, row).text.trim(), "3");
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

fn click(workbench: &mut Workbench, state: &SessionSnapshot, frame: &Frame, column: u16, row: u16) {
    for kind in [MouseKind::Press, MouseKind::Release] {
        workbench
            .mouse(
                &MouseEvent { kind, column, row },
                state,
                frame.width,
                frame.height,
            )
            .unwrap();
    }
}

#[test]
fn language_edits_ignore_the_original_text_under_right_column_padding() {
    let (mut workbench, mut state, frame) = split();
    state.buffers.push(editable_worktree_summary());
    let (column, _) = hit(&frame, "current");
    let (_, row) = hit(&frame, "removed Ω");
    click(&mut workbench, &state, &frame, column, row);

    assert!(workbench.code_action_target(&state).is_none());
    for name in [
        zess_protocol::FORMAT_COMMAND,
        zess_protocol::CODE_ACTION_COMMAND,
    ] {
        let mut effects = Vec::new();
        assert!(
            workbench
                .native(name, Value::Null, &state, &mut effects)
                .is_err()
        );
        assert!(effects.is_empty());
    }

    workbench.key("j", &state, 100).unwrap();
    let query = workbench.code_action_target(&state).unwrap();
    assert_eq!(query.source.pane.buffer_id, 7);
    assert_eq!(
        query.range,
        zess_protocol::TextRange {
            anchor: 14,
            head: 15
        }
    );
    let effects = command(&mut workbench, &state, zess_protocol::FORMAT_COMMAND);
    assert!(
        matches!(effects.as_slice(), [Effect::FormatDocument(source)] if source == &query.source)
    );
}

#[test]
fn review_quotes_track_the_source_when_the_right_column_visits_a_deletion() {
    let (mut workbench, state, frame) = split();
    let (column, _) = hit(&frame, "current");
    let (_, row) = hit(&frame, "removed Ω");
    click(&mut workbench, &state, &frame, column, row);
    assert_eq!(
        workbench.selected_lines(&state).unwrap(),
        ReviewQuote {
            source: ReviewSource::Index {
                path: "note.txt".into(),
                representation: IndexRepresentation::Worktree
            },
            start_line: 5,
            end_line: 5,
            code: "removed Ω\n".into(),
        }
    );
    workbench.key("j", &state, 100).unwrap();
    assert_eq!(
        workbench.selected_lines(&state).unwrap(),
        ReviewQuote {
            source: ReviewSource::Document {
                path: "note.txt".into()
            },
            start_line: 3,
            end_line: 3,
            code: "last line".into(),
        }
    );
}

#[test]
fn a_script_command_captures_the_deletion_before_the_cursor_moves() {
    let (mut workbench, state, frame) = split();
    let (column, _) = hit(&frame, "current");
    let (_, row) = hit(&frame, "removed Ω");
    click(&mut workbench, &state, &frame, column, row);

    let mut registry = Registry::<()>::default();
    registry.register_command(
        "excerpt",
        "Show selected lines",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::SelectedLines(()),
    );
    workbench.set_catalog(registry.binding_catalog());
    let mut effects = Vec::new();
    workbench
        .command(
            zess_plugin::CommandInvocation {
                name: "excerpt".into(),
                argument: Some("read".into()),
            },
            &state,
            &mut effects,
        )
        .unwrap();
    text_bindings(&mut workbench);
    workbench.key("j", &state, 100).unwrap();
    assert_eq!(workbench.selected_lines(&state).unwrap().code, "last line");
    let [Effect::Command(CommandAction::Invoke { name, argument, .. })] = effects.as_slice() else {
        panic!("expected a script invocation");
    };
    assert_eq!(name, "excerpt");
    assert_eq!(
        argument,
        &serde_json::json!({
            "argument": "read",
            "selected_lines": {
                "source": {"kind": "index", "path": "note.txt", "representation": "worktree"},
                "start_line": 5,
                "end_line": 5,
                "code": "removed Ω\n"
            }
        })
    );
}

#[test]
fn clicking_the_blank_half_of_a_deletion_visits_the_original_line() {
    let (mut workbench, state, frame) = split();
    let (column, _) = hit(&frame, "current");
    let (_, row) = hit(&frame, "removed Ω");
    let (_, padding) = hit(&frame, "padding");
    click(&mut workbench, &state, &frame, column, padding);
    assert!(workbench.active_git_baseline().is_none());
    // The right gutter contains the change marker, gap, one digit and a space.
    for x in column - 4..frame.width {
        let span = span_at(&frame, x, row);
        assert_eq!(span.style, "diff.filler");
        assert!(span.text.trim().is_empty());
    }
    click(&mut workbench, &state, &frame, column, row);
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
fn dragging_on_the_blank_half_of_a_deletion_selects_the_original_text() {
    let (mut workbench, state, frame) = split();
    let (column, _) = hit(&frame, "current");
    let (_, row) = hit(&frame, "removed Ω");
    for (kind, column) in [
        (MouseKind::Press, column),
        (MouseKind::Drag, column + 6),
        (MouseKind::Release, column + 6),
    ] {
        workbench
            .mouse(
                &MouseEvent { kind, column, row },
                &state,
                frame.width,
                frame.height,
            )
            .unwrap();
    }
    assert_eq!(workbench.key_context(&state).mode, ModeId::SELECT);
    let effects = command(&mut workbench, &state, "yank-to-clipboard");
    assert!(effects.iter().any(|effect| matches!(effect,
        Effect::ClipboardWrite { primary: false, text } if text == "removed"
    )));
}

#[test]
fn a_selection_from_the_current_side_copies_only_current_text_and_pure_deletions() {
    let (mut workbench, state, _) = split();
    for key in ["v", "j", "j", "j", "j"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert!(workbench.selected_lines(&state).is_err());
    let effects = command(&mut workbench, &state, "yank-to-clipboard");
    assert!(effects.iter().any(|effect| matches!(effect,
        Effect::ClipboardWrite { primary: false, text } if text == "current\nfirst\nx\nremoved Ω\nl"
    )));
}

#[test]
fn current_selection_includes_the_deletion_between_two_rewritten_lines() {
    let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "first(old)\nremoved\nsecond(old)\n",
        "first(new)\nsecond(new)\nextra\n",
    );
    let frame = project_frame_with_deletion(&mut workbench, &state, "removed");
    let (_, start) = hit(&frame, "first(new)");
    assert_eq!(hit(&frame, "removed").1, start + 1);
    assert_eq!(hit(&frame, "second(old)").1, start + 2);
    assert_eq!(hit(&frame, "second(new)").1, start + 2);
    assert_eq!(hit(&frame, "extra").1, start + 3);

    for kind in [MouseKind::Press, MouseKind::Release] {
        mouse(&mut workbench, &state, &frame, kind, "first(new)");
    }
    for key in ["v", "j", "j"] {
        workbench.key(key, &state, frame.width).unwrap();
    }
    let effects = command(&mut workbench, &state, "yank-to-clipboard");
    assert!(effects.iter().any(|effect| matches!(effect,
        Effect::ClipboardWrite { primary: false, text } if text == "first(new)\nremoved\ns"
    )));
}

#[test]
fn stage_hunk_after_moving_to_an_aligned_deletion_uses_the_whole_replacement() {
    let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let index = "first(old)\naaaa\nremoved\nsecond(old)\ncontext\nold tail\n";
    let current = "first(new)\nxxxx\nsecond(new)\ncontext\nnew tail\n";
    publish_project_file(&mut workbench, &state, &read, 7, index, current);
    let frame = project_frame_with_deletion(&mut workbench, &state, "removed");
    let (column, row) = hit(&frame, "xxxx");
    assert_eq!(hit(&frame, "aaaa").1, row);
    click(&mut workbench, &state, &frame, column, row);
    let pane = workbench.active_pane().unwrap();
    assert!(workbench.active_git_baseline().is_none());
    assert_eq!(workbench.documents.position(7, pane.view_id), Some((1, 0)));
    workbench.key("j", &state, frame.width).unwrap();
    let (text, _) = workbench.active_git_baseline().unwrap();
    assert_eq!(text.view(BASELINE_VIEW).cursor(), (2, 0));

    command(&mut workbench, &state, "git.diff.stage-hunk");
    let requests = workbench.documents.requests();
    let [
        DocumentRequest::Stage {
            buffer_id: 7,
            request,
            ..
        },
    ] = requests.as_slice()
    else {
        panic!("the deletion should stage one replacement");
    };
    assert_eq!(
        zess_git::stage_changes(index, current, &request.changes).unwrap(),
        "first(new)\nxxxx\nsecond(new)\ncontext\nold tail\n"
    );
}

#[test]
fn unstage_hunk_after_clicking_a_deletion_in_the_right_column_uses_the_whole_replacement() {
    let mut state = SessionSnapshot::default();
    state.editor_options.mouse = true;
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    text_bindings(&mut workbench);
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    let files = ["note.txt"];
    publish_project_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        git_worktree_snapshot(&state, &files, &files, &[]),
        &[],
    );
    let [live] = comparison_reads(&workbench).try_into().unwrap();
    let read = publish_staged_worktree(
        &mut workbench,
        &state,
        &live,
        7,
        "first(new)\nsecond(new)\n",
    );
    publish_comparison(
        &mut workbench,
        &state,
        &read,
        9,
        GitComparison::Staged {
            original_oid: "head".into(),
            staged_oid: "a".repeat(40),
            target: read.3.clone(),
            baseline: "first(old)\nremoved\nsecond(old)\n".into(),
            patch_revision: Some(7),
            hunks: vec![StagedHunk {
                change: zess_git::LineChange {
                    original: 0..3,
                    modified: 0..2,
                },
                rows: PatchRow(3)..=PatchRow(7),
            }],
        },
    );
    publish_project_snapshot(
        &mut workbench,
        &state,
        9,
        DiffSide::Staged,
        "first(new)\nsecond(new)\n",
    );
    let frame = project_frame_with_deletion(&mut workbench, &state, "removed");
    let (column, _) = hit(&frame, "first(new)");
    let (_, row) = hit(&frame, "removed");
    click(&mut workbench, &state, &frame, column, row);
    let (text, _) = workbench.active_git_baseline().unwrap();
    assert_eq!(text.view(BASELINE_VIEW).cursor(), (1, 0));

    let effects = command(&mut workbench, &state, "git.diff.unstage-hunk");
    let [Effect::Command(CommandAction::ApplyPagePatch { request, .. })] = effects.as_slice()
    else {
        panic!("the deletion should reverse the staged replacement");
    };
    assert_eq!(request.side, DiffSide::Staged);
    assert_eq!(request.rows, [PatchRow(3)..=PatchRow(7)]);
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
        language: zess_protocol::LanguageCapabilities::default(),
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

#[test]
fn stage_hunk_after_clicking_wrap_padding_uses_the_change_on_that_row() {
    let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let index = format!("first(old)\ncontext\nsecond({} @)\n", "a".repeat(90));
    let current = "first(new)\ncontext\nsecond(new)\n";
    publish_project_file(&mut workbench, &state, &read, 7, &index, current);
    let frame = project_frame_with_deletion(&mut workbench, &state, "first(old)");
    let (column, row) = hit(&frame, "first(new)");
    click(&mut workbench, &state, &frame, column, row);
    let (_, last) = hit(&frame, "@");
    assert!(last > hit(&frame, "second(new)").1);
    click(&mut workbench, &state, &frame, column, last);
    command(&mut workbench, &state, "git.diff.stage-hunk");
    let requests = workbench.documents.requests();
    let [DocumentRequest::Stage { request, .. }] = requests.as_slice() else {
        panic!("clicking the second change should stage a single hunk");
    };
    assert_eq!(
        zess_git::stage_changes(&index, current, &request.changes).unwrap(),
        "first(old)\ncontext\nsecond(new)\n"
    );
}
