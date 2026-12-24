use super::*;

#[test]
fn unified_selection_includes_deletions_between_current_lines_and_blocks_edits() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "shared\nold Ω\nend",
        "shared\nnew text\nend",
    );
    command(&mut workbench, &state, "git.diff.layout.unified");
    let frame = project_frame_with_deletion(&mut workbench, &state, "old Ω");
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "shared");
    mouse(&mut workbench, &state, &frame, MouseKind::Release, "shared");
    for key in ["v", "j", "j", "l"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert!(workbench.git_selection_side(&state).is_none());
    for name in ["delete", "diff.apply-selection"] {
        let mut effects = Vec::new();
        assert!(
            workbench
                .native(name, Value::Null, &state, &mut effects)
                .is_err()
        );
        assert!(effects.is_empty());
        assert!(workbench.documents.requests().is_empty());
    }
    let effects = command(&mut workbench, &state, "yank-to-clipboard");
    assert!(effects.iter().any(|effect| matches!(effect,
        Effect::ClipboardWrite { primary: false, text } if text == "shared\nold Ω\nne"
    )));
}

#[test]
fn counted_selection_between_deletions_includes_the_intervening_addition() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "old first\nshared\nold last",
        "new first\nshared\nnew last",
    );
    command(&mut workbench, &state, "git.diff.layout.unified");
    let frame = project_frame_with_deletion(&mut workbench, &state, "old first");
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "old first",
    );
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Release,
        "old first",
    );
    workbench.key("v", &state, 100).unwrap();
    command(&mut workbench, &state, "count-3");
    workbench.key("j", &state, 100).unwrap();
    let effects = command(&mut workbench, &state, "yank-to-clipboard");
    assert!(effects.iter().any(|effect| matches!(effect,
        Effect::ClipboardWrite { primary: false, text } if text == "old first\nnew first\nshared\no"
    )));
}

#[test]
fn unified_source_selections_copy_intervening_deletions_once() {
    for (commands, expected) in [
        (
            &[
                "select-mode",
                "move-word-end-forward",
                "move-word-end-forward",
            ][..],
            "first\nremoved\nlast",
        ),
        (&["count-2", "select-lines"][..], "first\nremoved\nlast"),
        (&["select-mode", "page-half-down"][..], "first\nremoved\nl"),
    ] {
        let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
        let [read] = comparison_reads(&workbench).try_into().unwrap();
        publish_project_file(
            &mut workbench,
            &state,
            &read,
            7,
            "first\nremoved\nlast",
            "first\nlast",
        );
        command(&mut workbench, &state, "git.diff.layout.unified");
        let frame = project_frame_with_deletion(&mut workbench, &state, "removed");
        mouse(&mut workbench, &state, &frame, MouseKind::Press, "first");
        mouse(&mut workbench, &state, &frame, MouseKind::Release, "first");
        for name in commands {
            command(&mut workbench, &state, name);
        }
        let effects = command(&mut workbench, &state, "yank-to-clipboard");
        assert!(
            effects.iter().any(|effect| matches!(effect,
                Effect::ClipboardWrite { primary: false, text } if text == expected
            )),
            "{commands:?}"
        );
    }
}

#[test]
fn unified_horizontal_selection_crosses_the_line_ending_before_an_addition() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(&mut workbench, &state, &read, 7, "old Ω\r\n", "new\r\n");
    command(&mut workbench, &state, "git.diff.layout.unified");
    let frame = project_frame_with_deletion(&mut workbench, &state, "old Ω");
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "new");
    mouse(&mut workbench, &state, &frame, MouseKind::Release, "new");
    for key in ["v", "h", "h"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let effects = command(&mut workbench, &state, "yank-to-clipboard");
    assert!(effects.iter().any(|effect| matches!(effect,
        Effect::ClipboardWrite { primary: false, text } if text == "Ω\r\nn"
    )));
}

#[test]
fn dragging_from_an_addition_to_a_deletion_copies_both_in_display_order() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(&mut workbench, &state, &read, 7, "old Ω", "new text");
    command(&mut workbench, &state, "git.diff.layout.unified");
    let frame = workbench.render(&state, 100, 12).unwrap();
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "w text");
    mouse(&mut workbench, &state, &frame, MouseKind::Drag, "Ω");
    mouse(&mut workbench, &state, &frame, MouseKind::Release, "Ω");
    let effects = command(&mut workbench, &state, "yank-to-clipboard");
    assert!(effects.iter().any(|effect| matches!(effect,
        Effect::ClipboardWrite { primary: false, text } if text == "Ω\nnew"
    )));
}

#[test]
fn keyboard_selection_yanks_across_project_files_to_the_chosen_register() {
    let (mut workbench, mut state) = open_project_diff_for(&["alpha.txt", "beta.txt"]);
    state.styles = diff_styles();
    let [alpha] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(
        &mut workbench,
        &state,
        &alpha,
        7,
        "before A\n",
        "alpha\tΩ\n",
    );
    let [beta] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(&mut workbench, &state, &beta, 8, "original B", "beta live");
    command(&mut workbench, &state, "git.diff.layout.unified");
    let frame = workbench.render(&state, 100, 12).unwrap();
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "Ω");
    mouse(&mut workbench, &state, &frame, MouseKind::Release, "Ω");
    command(&mut workbench, &state, "goto-line-start");

    workbench.key("v", &state, 100).unwrap();
    command(&mut workbench, &state, "select-register");
    workbench.key("+", &state, 100).unwrap();
    for key in ["j", "l"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 8);
    assert_eq!(workbench.key_context(&state).mode, ModeId::SELECT);
    let frame = workbench.render(&state, 100, 12).unwrap();
    let (column, row) = hit(&frame, "Ω");
    assert_eq!(span_at(&frame, column, row).style, "selection");

    assert!(workbench.git_selection_side(&state).is_none());
    let mut effects = Vec::new();
    let result = workbench.native("diff.apply-selection", Value::Null, &state, &mut effects);
    assert!(result.is_err());
    assert!(effects.is_empty());
    assert!(workbench.documents.requests().is_empty());

    let effects = workbench.key("y", &state, 100).unwrap();
    assert!(effects.iter().any(|effect| matches!(effect,
        Effect::ClipboardWrite { primary: false, text } if text == "alpha\tΩ\nor"
    )));
    assert_eq!(workbench.key_context(&state).mode, ModeId::NORMAL);
}

#[test]
fn dragging_backwards_across_project_files_copies_in_file_order_after_layout_switch() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt", "beta.txt"]);
    let [alpha] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(&mut workbench, &state, &alpha, 7, "before A", "alpha Ω");
    let [beta] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(&mut workbench, &state, &beta, 8, "before B", "beta live");
    command(&mut workbench, &state, "git.diff.layout.unified");
    let frame = workbench.render(&state, 100, 12).unwrap();
    let (_, row) = hit(&frame, "beta live");
    let gutter = u16::try_from(document_column(&workbench, &frame))
        .expect("the editor area begins within the terminal width");
    workbench
        .mouse(
            &MouseEvent {
                kind: MouseKind::Press,
                column: gutter,
                row,
            },
            &state,
            frame.width,
            frame.height,
        )
        .unwrap();
    mouse(&mut workbench, &state, &frame, MouseKind::Drag, "Ω");
    mouse(&mut workbench, &state, &frame, MouseKind::Release, "Ω");
    assert_eq!(workbench.key_context(&state).mode, ModeId::NORMAL);

    mouse(&mut workbench, &state, &frame, MouseKind::Press, "ta live");
    for marker in ["live", "before A", "alpha Ω", "Ω"] {
        let frame = workbench.render(&state, 100, 12).unwrap();
        mouse(&mut workbench, &state, &frame, MouseKind::Drag, marker);
    }
    let frame = workbench.render(&state, 100, 12).unwrap();
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Release,
        "alpha Ω",
    );
    mouse(&mut workbench, &state, &frame, MouseKind::Drag, "beta live");
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 7);
    assert_eq!(workbench.key_context(&state).mode, ModeId::SELECT);

    command(&mut workbench, &state, "git.diff.layout.toggle");
    workbench.render(&state, 100, 12).unwrap();
    let effects = command(&mut workbench, &state, "yank-to-clipboard");
    assert!(effects.iter().any(|effect| matches!(effect,
        Effect::ClipboardWrite { primary: false, text } if text == "Ω\nbefore B\nbet"
    )));
}

#[test]
fn a_split_diff_copies_the_baseline_cursor_and_moves_independently() {
    let (mut workbench, state) = show_folded_project_diff();
    command(&mut workbench, &state, "git.diff.layout.unified");
    let original = workbench.active_pane().unwrap();
    workbench.key("h", &state, 100).unwrap();
    command(&mut workbench, &state, "vsplit");
    let baseline = |workbench: &Workbench| {
        workbench
            .active_git_baseline()
            .map(|(text, _)| text.view(BASELINE_VIEW).cursor())
    };
    assert_eq!(baseline(&workbench), Some((0, "old opening".len())));
    workbench.key("l", &state, 100).unwrap();
    assert_eq!(baseline(&workbench), None);
    workbench.focus_pane(original.view_id);
    assert_eq!(baseline(&workbench), Some((0, "old opening".len())));
    assert!(comparison_reads(&workbench).is_empty());
}

#[test]
fn a_split_diff_keeps_the_cross_file_selection_when_the_original_clears_it() {
    let (mut workbench, state) = open_two_file_project_diff();
    command(&mut workbench, &state, "git.diff.layout.unified");
    let frame = workbench.render(&state, 100, 12).unwrap();
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "alpha live",
    );
    mouse(&mut workbench, &state, &frame, MouseKind::Drag, "beta live");
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Release,
        "beta live",
    );
    let original = workbench.active_pane().unwrap();
    command(&mut workbench, &state, "vsplit");
    let copy = workbench.active_pane().unwrap();
    workbench.focus_pane(original.view_id);
    command(&mut workbench, &state, "escape");
    assert_eq!(workbench.key_context(&state).mode, ModeId::NORMAL);
    workbench.focus_pane(copy.view_id);
    assert_eq!(workbench.key_context(&state).mode, ModeId::SELECT);
    let effects = command(&mut workbench, &state, "yank-to-clipboard");
    assert!(effects.iter().any(|effect| matches!(effect,
        Effect::ClipboardWrite { primary: false, text } if text == "alpha live\nbeta base\nb"
    )));
}

#[test]
fn a_split_sidebar_opens_its_own_diff_without_moving_the_original_selection() {
    let (mut workbench, state) = open_two_file_project_diff();
    let sidebar = workbench.active_pane().unwrap().view_id;
    let original = project_pane(&workbench);
    command(&mut workbench, &state, "hsplit");
    let copy = workbench.active_pane().unwrap().view_id;
    assert_ne!(copy, sidebar);
    assert!(workbench.git_sidebar_focused());
    command(&mut workbench, &state, "data.move-down");
    assert!(workbench.git_sidebar_focused());
    command(&mut workbench, &state, "git.sidebar.open");
    let opened = workbench.active_document(&state).unwrap();
    assert_ne!(opened.view_id, original.view_id);
    assert_eq!(opened.buffer_id, 8);
    workbench.focus_pane(sidebar);
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:alpha.txt")
    );
    command(&mut workbench, &state, "git.sidebar.open");
    assert_eq!(workbench.active_document(&state), Some(original));
    assert!(comparison_reads(&workbench).is_empty());
}

#[test]
fn restoring_git_reconnects_the_sidebar_to_the_selected_file() {
    let (mut workbench, mut state) = open_two_file_project_diff();
    command(&mut workbench, &state, "data.move-down");
    let restored = restore_project(&workbench, &mut state, &["alpha.txt", "beta.txt"]);
    assert!(restored.git_sidebar_focused());
    let panes = restored.pane_rectangles(161, 24);
    assert_eq!((panes[0].1.width, panes[1].1.width), (40, 120));
    let [read] = comparison_reads(&restored).try_into().unwrap();
    assert_eq!(read.3.path, "beta.txt");
    assert_eq!(
        restored.git.as_ref().unwrap().pages.primary_item(),
        Some("file:beta.txt")
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The reconnect carries one sidebar through a refresh and a newer selection so the test can check which request is replayed and which result is ignored."
)]
fn reconnecting_the_sidebar_replays_the_new_selection_and_ignores_the_previous_refresh() {
    let state = SessionSnapshot::default();
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    command(&mut workbench, &state, "git.sidebar");
    let (subscription, generation) = workbench
        .pages
        .take_requests()
        .into_iter()
        .find_map(|message| match message {
            ClientMessage::Resource {
                request:
                    ResourceRequest::Subscribe {
                        subscription_id,
                        input,
                        source,
                        ..
                    },
            } if source.kind.as_str() == "git-sidebar" => Some((subscription_id, input.generation)),
            _ => None,
        })
        .unwrap();
    let action = |workbench: &mut Workbench, generation, request| {
        publish_git_update(
            workbench,
            &state,
            subscription,
            generation,
            ResourceUpdateKind::Page,
            vec![request],
            None,
        );
    };
    action(
        &mut workbench,
        generation,
        HostRequest::Action {
            name: "git.open-comparison".into(),
            argument: json!({ "side": "unstaged", "path": "a" }),
        },
    );
    let [initial] = comparison_reads(&workbench).try_into().unwrap();
    let first_comparison = || GitComparison::Unstaged {
        target: initial.3.clone(),
        baseline: index_snapshot("a", "a-index", "first file\n"),
    };
    publish_comparison(&mut workbench, &state, &initial, 8, first_comparison());
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 8);
    command(&mut workbench, &state, "git.sidebar.focus");
    action(
        &mut workbench,
        initial.1,
        HostRequest::RefreshGitComparisons { paths: None },
    );
    let [refresh] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(refresh.3, initial.3);
    action(
        &mut workbench,
        refresh.1,
        HostRequest::Action {
            name: "git.open-comparison".into(),
            argument: json!({ "side": "staged", "path": "b", "original_path": "b-old" }),
        },
    );
    let [selection] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(
        (selection.2, selection.3.path.as_str()),
        (DiffSide::Staged, "b")
    );
    action(
        &mut workbench,
        selection.1,
        HostRequest::RefreshGitComparisons { paths: None },
    );
    publish_comparison(&mut workbench, &state, &refresh, 9, first_comparison());
    assert!(comparison_reads(&workbench).is_empty());
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 8);

    workbench.split_pane(Axis::Vertical, &state).unwrap();
    let split = workbench.active_pane().unwrap();
    assert_ne!(split.view_id, 1);
    workbench.reconnect();
    let [replayed] = comparison_reads(&workbench).try_into().unwrap();
    assert_ne!(replayed.0, selection.0);
    assert_eq!((&replayed.2, &replayed.3), (&selection.2, &selection.3));
    let selected_comparison = || GitComparison::Staged {
        target: selection.3.clone(),
        baseline: "second file\n".into(),
        patch_revision: None,
        hunks: Vec::new(),
    };
    publish_comparison(
        &mut workbench,
        &state,
        &selection,
        10,
        selected_comparison(),
    );
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 8);
    publish_comparison(&mut workbench, &state, &replayed, 11, selected_comparison());
    assert_eq!(workbench.active_pane(), Some(split));
    workbench.focus_pane(1);
    assert_eq!(
        workbench.active_pane().unwrap(),
        DocumentPane {
            view_id: 1,
            buffer_id: 11
        }
    );
    assert!(workbench.active_git_comparison());
}

#[test]
fn built_in_diff_yanks_source_text_with_ordinary_selections() {
    let (mut workbench, state) = browser();
    text_bindings(&mut workbench);
    let raw = concat!(
        "diff --git a/note.txt b/note.txt\n",
        "--- /dev/null\n",
        "+++ b/note.txt\n",
        "@@ -0,0 +1,2 @@\n",
        "+\tlet café = 1;\n",
        "+next\n",
    );
    publish(
        &mut workbench,
        &state,
        git_diff(vec![file("note.txt", raw, None)]),
        true,
    );

    let frame = workbench.render(&state, 100, 18).unwrap();
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "café");
    for key in ["m", "i", "w", "y"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let mut document = workbench.documents.draft("");
    document.execute(1, TextCommand::PasteBefore).unwrap();
    assert_eq!(document.text(), "café");

    let (column, row) = hit(&frame, "let");
    workbench
        .mouse(
            &MouseEvent {
                kind: MouseKind::Press,
                column: column - 1,
                row,
            },
            &state,
            frame.width,
            frame.height,
        )
        .unwrap();
    for key in ["v", "l", "l", "l", "space"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let effects = workbench.key("y", &state, 100).unwrap();
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::ClipboardWrite { primary: false, text } if text == "\tlet"
    )));
    assert_eq!(
        patch(&mut workbench, &state).rows,
        [PatchRow(4)..=PatchRow(4)]
    );

    let refreshed = raw.replace("+next", "+updated");
    publish(
        &mut workbench,
        &state,
        git_diff(vec![file("note.txt", &refreshed, None)]),
        false,
    );
    assert_eq!(
        patch(&mut workbench, &state).rows,
        [PatchRow(4)..=PatchRow(4)]
    );
}

#[test]
fn unified_project_diff_keeps_selection_on_the_baseline_while_the_worktree_shrinks() {
    let (mut workbench, state) = show_folded_project_diff();
    command(&mut workbench, &state, "git.diff.layout.unified");
    let frame = workbench.render(&state, 100, 48).unwrap();
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "old closing",
    );
    workbench.key("v", &state, 100).unwrap();
    let pane = workbench.active_pane().unwrap();
    workbench
        .documents
        .edit(pane.buffer_id, pane.view_id, |text| {
            text.replace_line_range(pane.view_id, 1..text.line_count(), String::new())
        })
        .unwrap();

    workbench.key("k", &state, 100).unwrap();
    let (text, _) = workbench.active_git_baseline().unwrap();
    let selection = &text.selections(BASELINE_VIEW)[0];
    assert_eq!((selection.anchor_row, selection.row), (19, 18));
}

#[test]
fn clicking_a_change_in_the_source_preview_keeps_its_whole_block_selected() {
    let (mut workbench, state) = browser();
    publish(
        &mut workbench,
        &state,
        git_diff(vec![file("note.txt", REPLACEMENT, None)]),
        false,
    );
    let frame = workbench.render(&state, 100, 18).unwrap();
    assert!(selected(&frame).is_empty());
    assert_eq!(workbench.pages.scope(), Some("git"));

    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        " third addition",
    );
    let frame = workbench.render(&state, 100, 18).unwrap();
    assert_eq!(
        selected(&frame),
        ["before", "after   ␛", "second addition", "third addition"]
    );
    for (text, role) in [("before", "diff.deleted"), ("after   ␛", "diff.added")] {
        let (column, row) = hit(&frame, text);
        let gutter = assert_diff_gutter(&frame, column, row, role);
        assert_eq!(gutter.style, format!("{role}.gutter"));
        assert_eq!(span_at(&frame, column, row).style, role);
        assert_eq!(span_at(&frame, frame.width - 2, row).style, role);
    }
    assert!(frame.cursor.is_some());
    assert!(!frame.rows.iter().flat_map(|row| &row.spans).any(|span| {
        span.text.contains('\x1b')
            || span.text.contains("selected file") && span.style.starts_with("selection")
    }));
    assert_eq!(
        patch(&mut workbench, &state).rows,
        [PatchRow(6)..=PatchRow(9)]
    );

    command(&mut workbench, &state, "preview.return");
    let frame = workbench.render(&state, 100, 18).unwrap();
    assert!(selected(&frame).is_empty());
    assert!(frame.rows.iter().flat_map(|row| &row.spans).any(|span| {
        span.text.contains("selected file") && span.style.starts_with("selection")
    }));
    assert!(frame.cursor.is_none());
}

#[test]
fn dragging_diff_rows_selects_a_range_that_survives_refresh() {
    let (mut workbench, state) = browser();
    let content = |raw| git_diff(vec![file("note.txt", raw, None)]);
    publish(&mut workbench, &state, content(REPLACEMENT), true);
    let frame = workbench.render(&state, 100, 18).unwrap();
    mouse(&mut workbench, &state, &frame, MouseKind::Press, " after");
    publish(&mut workbench, &state, content(REPLACEMENT), false);
    let frame = workbench.render(&state, 100, 18).unwrap();
    for (kind, marker) in [
        (MouseKind::Drag, " second addition"),
        (MouseKind::Release, " second addition"),
        (MouseKind::Drag, " third addition"),
    ] {
        mouse(&mut workbench, &state, &frame, kind, marker);
    }
    let frame = workbench.render(&state, 100, 18).unwrap();
    assert_eq!(selected(&frame), ["after   ␛", "second addition"]);

    let frame = workbench.render(&state, 100, 6).unwrap();
    let position = workbench.pages.snapshot().stack[0].preview.clone().unwrap();
    assert!(position.scroll > 0);

    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        " second addition",
    );
    let changed = REPLACEMENT.replace("+third addition", "+updated addition");
    publish(&mut workbench, &state, content(&changed), false);
    let frame = workbench.render(&state, 100, 6).unwrap();
    mouse(&mut workbench, &state, &frame, MouseKind::Drag, " before");
    let frame = workbench.render(&state, 100, 6).unwrap();
    assert_eq!(selected(&frame), ["second addition"]);
    assert_eq!(
        workbench.pages.snapshot().stack[0].preview.as_ref(),
        Some(&position)
    );
    assert!(frame.cursor.is_some());
    assert_eq!(
        patch(&mut workbench, &state).rows,
        [PatchRow(8)..=PatchRow(8)]
    );
}

#[test]
fn clicking_a_scrolled_diff_with_a_range_selects_the_line_under_the_pointer() {
    let (mut workbench, state) = browser();
    let mut raw =
        String::from("diff --git a/new b/new\n--- /dev/null\n+++ b/new\n@@ -0,0 +1,30 @@\n");
    raw.extend((0..30).map(|line| format!("+line {line:02}\n")));
    publish(
        &mut workbench,
        &state,
        git_diff(vec![file("new", &raw, None)]),
        true,
    );
    command(&mut workbench, &state, "diff.range-selection");
    command(&mut workbench, &state, "diff.move-next");
    command(&mut workbench, &state, "preview.return");
    let frame = workbench.render(&state, 100, 10).unwrap();
    let (column, row) = hit(&frame, "Unstaged");
    let scroll = MouseEvent {
        kind: MouseKind::ScrollDown,
        column,
        row,
    };
    for _ in 0..4 {
        workbench
            .mouse(&scroll, &state, frame.width, frame.height)
            .unwrap();
    }
    let frame = workbench.render(&state, 100, 10).unwrap();
    assert_eq!(workbench.pages.scope(), Some("git"));
    assert!(selected(&frame).is_empty());
    let clicked = hit(&frame, " line 12");
    mouse(&mut workbench, &state, &frame, MouseKind::Press, " line 12");
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Release,
        " line 12",
    );

    let frame = workbench.render(&state, 100, 10).unwrap();
    assert_eq!(workbench.pages.scope(), Some("git-diff"));
    assert_eq!(hit(&frame, " line 12"), clicked);
    assert_eq!(selected(&frame), ["line 12"]);
    assert_eq!(
        patch(&mut workbench, &state).rows,
        [PatchRow(16)..=PatchRow(16)]
    );
}

#[test]
fn clicking_patch_metadata_preserves_the_selected_source_line() {
    let (mut workbench, state) = browser();
    let raw = concat!(
        "diff --git a/note.txt b/note.txt\n",
        "index 1111111..2222222 100644\n",
        "--- a/note.txt\n",
        "+++ b/note.txt\n",
        "@@ -5,2 +8,2 @@\n",
        " context\n",
        "-before\n",
        "\\ No newline at end of file\n",
        "+after\n",
    );
    publish(
        &mut workbench,
        &state,
        PreviewContent::Diff { text: raw.into() },
        true,
    );
    command(&mut workbench, &state, "diff.toggle-selection");
    let frame = workbench.render(&state, 100, 18).unwrap();
    for marker in [
        "diff --git",
        "index 1111111",
        "--- a/note.txt",
        "+++ b/note.txt",
        "@@ -5,2 +8,2 @@",
        "No newline at end",
    ] {
        mouse(&mut workbench, &state, &frame, MouseKind::Press, marker);
        let frame = workbench.render(&state, 100, 18).unwrap();
        assert_eq!(selected(&frame), ["-before"], "{marker}");
    }

    command(&mut workbench, &state, "diff.range-selection");
    command(&mut workbench, &state, "diff.move-next");
    let frame = workbench.render(&state, 100, 18).unwrap();
    assert_eq!(selected(&frame), ["-before", "+after"]);
    for (marker, expected) in [(" context", "8 "), ("-before", "6 "), ("+after", "9 ")] {
        let (_, row) = hit(&frame, marker);
        let numbers = frame.rows[usize::from(row)]
            .spans
            .iter()
            .filter(|span| span.style.starts_with("linenr"))
            .map(|span| span.text.trim_start())
            .collect::<Vec<_>>();
        assert_eq!(numbers, [expected]);
    }
    assert!(frame.cursor.is_none());
}

#[test]
fn a_mapped_change_selects_the_original_patch_rows_in_block_and_line_modes() {
    let (mut workbench, state) = browser();
    let raw = concat!(
        "diff --git a/note.txt b/note.txt\n",
        "index 1111111..2222222 100644\n",
        "--- a/note.txt\n",
        "+++ b/note.txt\n",
        "@@ -1,4 +1,4 @@\n",
        "-old-a1\n-old-a2\n+new-a1\n+new-a2\n context\n-old-b\n+new-b\n",
    );
    let rendered = concat!(
        "\x1b]1717;1;f;;;note.txt\x07note.txt for review\n",
        "\x1b]1717;1;d;1;1;note.txt\x07\x1b]1717;1;a;1;;note.txt\x07A first\n",
        "\x1b]1717;1;d;4;4;note.txt\x07\x1b]1717;1;a;4;;note.txt\x07B only\n",
        "\x1b]1717;1;d;1;2;note.txt\x07\x1b]1717;1;a;2;;note.txt\x07A second\n",
    );
    publish(
        &mut workbench,
        &state,
        git_diff(vec![file("note.txt", raw, Some(rendered))]),
        false,
    );
    let frame = workbench.render(&state, 100, 18).unwrap();
    assert!(selected(&frame).is_empty());
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "A second");
    for (next, expected) in [
        (None, vec!["A first", "A second"]),
        (Some("diff.move-next"), vec!["B only"]),
        (Some("diff.move-previous"), vec!["A first", "A second"]),
    ] {
        if let Some(next) = next {
            command(&mut workbench, &state, next);
        }
        let frame = workbench.render(&state, 100, 18).unwrap();
        assert_eq!(selected(&frame), expected);
        assert!(frame.cursor.is_none());
    }
    let request = patch(&mut workbench, &state);
    assert_eq!(request.target.path, "note.txt");
    assert_eq!(
        request.rows,
        [
            PatchRow(5)..=PatchRow(5),
            PatchRow(6)..=PatchRow(6),
            PatchRow(7)..=PatchRow(7),
            PatchRow(8)..=PatchRow(8),
        ]
    );

    command(&mut workbench, &state, "diff.toggle-selection");
    let frame = workbench.render(&state, 100, 18).unwrap();
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "A second");
    let frame = workbench.render(&state, 100, 18).unwrap();
    assert_eq!(selected(&frame), ["A second"]);
    assert_eq!(
        patch(&mut workbench, &state).rows,
        [PatchRow(6)..=PatchRow(6), PatchRow(8)..=PatchRow(8)]
    );
}

#[test]
fn clicking_a_scrolled_external_preview_focuses_the_clicked_file() {
    let (mut workbench, state) = browser();
    let output = |label| {
        let mut text = String::new();
        for row in 0..8 {
            writeln!(text, "\x1b[31m{label} rendered {row:02}\x1b[0m").unwrap();
        }
        text
    };
    let first = output("first file");
    let second = output("second file");
    let first_raw = REPLACEMENT.replace("note.txt", "first.txt");
    let second_raw = REPLACEMENT
        .replace("note.txt", "second.txt")
        .replace("before", "second before");
    publish(
        &mut workbench,
        &state,
        git_diff(vec![
            file("first.txt", &first_raw, Some(&first)),
            file("second.txt", &second_raw, Some(&second)),
        ]),
        false,
    );
    let frame = workbench.render(&state, 100, 10).unwrap();
    let (column, row) = hit(&frame, "first file rendered 00");
    assert!(frame.rows[usize::from(row)].spans.iter().any(|span| {
        span.text.contains("first file rendered 00")
            && frame.styles[&span.style].foreground == Some(StyleColor::Indexed(1))
    }));
    for _ in 0..10 {
        workbench
            .mouse(
                &MouseEvent {
                    kind: MouseKind::ScrollDown,
                    column,
                    row,
                },
                &state,
                frame.width,
                frame.height,
            )
            .unwrap();
    }
    let frame = workbench.render(&state, 100, 10).unwrap();
    assert_eq!(workbench.pages.scope(), Some("git"));
    assert!(selected(&frame).is_empty());
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "second file rendered 07",
    );
    let frame = workbench.render(&state, 100, 10).unwrap();
    assert_eq!(workbench.pages.scope(), Some("git-diff"));
    assert!(selected(&frame).iter().any(|row| row == "-second before"));
    assert!(
        frame
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .all(|span| { !span.text.contains("file rendered") })
    );
    assert_eq!(patch(&mut workbench, &state).target.path, "second.txt");

    command(&mut workbench, &state, "diff.toggle-selection");
    command(&mut workbench, &state, "diff.move-next");
    command(&mut workbench, &state, "preview.return");
    let frame = workbench.render(&state, 100, 10).unwrap();
    hit(&frame, "second file rendered 00");
    assert!(selected(&frame).is_empty());
    command(&mut workbench, &state, "preview.focus");
    let frame = workbench.render(&state, 100, 10).unwrap();
    assert_eq!(selected(&frame), ["+after  ␛"]);
    let request = patch(&mut workbench, &state);
    assert_eq!(request.target.path, "second.txt");
    assert_eq!(request.rows, [PatchRow(7)..=PatchRow(7)]);
}

#[test]
fn mapped_file_headers_preserve_selection_and_source_navigation_uses_the_clicked_file() {
    let (mut workbench, state) = browser();
    let make_file = |name: &str| {
        let path = format!("dir/{name}.txt");
        let raw = format!(
            "diff --git a/{path} b/{path}\nindex 1111111..2222222 100644\n--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-old\n+new\n"
        );
        let rendered = format!(
            "\x1b]1717;1;d;1;1;{path}\x07{name} old\n\x1b]1717;1;a;1;;{path}\x07{name} new\n"
        );
        let mut file = file(&path, &raw, Some(&rendered));
        file.rendered.as_mut().unwrap().file_header = true;
        file
    };
    publish(
        &mut workbench,
        &state,
        git_diff(vec![make_file("first"), make_file("second")]),
        false,
    );
    let frame = workbench.render(&state, 100, 18).unwrap();
    hit(&frame, "dir/first.txt");
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "dir/second.txt",
    );
    let frame = workbench.render(&state, 100, 18).unwrap();
    assert_eq!(selected(&frame), ["first old", "first new"]);
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "second new",
    );
    let frame = workbench.render(&state, 100, 18).unwrap();
    assert_eq!(selected(&frame), ["second old", "second new"]);
    let request = patch(&mut workbench, &state);
    assert_eq!(request.target.path, "dir/second.txt");
    assert_eq!(
        request.rows,
        [PatchRow(5)..=PatchRow(5), PatchRow(6)..=PatchRow(6)]
    );
    workbench.pages.take_requests();
    command(&mut workbench, &state, "diff.edit-source");
    assert!(matches!(
        workbench.pages.take_requests().as_slice(),
        [ClientMessage::Resource {
            request: ResourceRequest::Update {
                event: ResourceEvent::OpenSource {path, line: 0, fullscreen: true},
                ..
            }
        }] if path == "dir/second.txt"
    ));
}

#[test]
fn diff_search_marks_the_matching_row_within_a_selected_change_block() {
    let (mut workbench, state) = browser();
    let mut registry = Registry::<()>::default();
    for (scope, mode, key, command) in [
        ("diff", "normal", "/", "diff.search-forward"),
        ("diff", "normal", "?", "diff.search-backward"),
        ("diff", "normal", "n", "diff.search-next"),
        ("diff", "normal", "N", "diff.search-previous"),
        ("global", "prompt", "Enter", "prompt.submit"),
        ("global", "prompt", "Esc", "prompt.cancel"),
    ] {
        registry.register_action(
            command,
            command,
            zess_plugin::CommandScope::Workspace,
            CommandImplementation::Native,
        );
        registry
            .keymap
            .map(scope, mode, vec![key.into()], Some(command.into()));
    }
    workbench.set_catalog(registry.binding_catalog());
    publish(
        &mut workbench,
        &state,
        git_diff(vec![file(
            "note.txt",
            REPLACEMENT,
            Some("formatted diff without row metadata\n"),
        )]),
        true,
    );

    let match_line = |workbench: &mut Workbench| {
        let frame = workbench.render(&state, 100, 18).unwrap();
        let selected = selected(&frame);
        let line = frame
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .find(|span| span.style == "selection.match")
            .map(|span| {
                let line = span.text.trim_end();
                assert!(selected.iter().any(|selected| selected == line));
                line.to_owned()
            });
        (line, frame.prompt)
    };
    assert_eq!(match_line(&mut workbench), (None, String::new()));
    let block = patch(&mut workbench, &state).rows;

    for key in ["/", "a", "d", "d", "i", "t", "i", "o", "n"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert_eq!(
        match_line(&mut workbench),
        (Some("+second addition".into()), "search:addition".into())
    );
    for key in ["Enter", "n"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert_eq!(
        match_line(&mut workbench),
        (Some("+third addition".into()), String::new())
    );
    workbench.key("N", &state, 100).unwrap();
    assert_eq!(
        match_line(&mut workbench),
        (Some("+second addition".into()), String::new())
    );
    assert_eq!(patch(&mut workbench, &state).rows, block);

    for key in ["?", "a", "d", "d", "i", "t", "i", "o", "n"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert_eq!(
        match_line(&mut workbench),
        (
            Some("+third addition".into()),
            "reverse search:addition".into()
        )
    );
    workbench.key("Esc", &state, 100).unwrap();
    assert_eq!(
        match_line(&mut workbench),
        (Some("+second addition".into()), String::new())
    );
}

#[test]
fn changing_a_mapped_diff_cancels_search_and_retains_the_presearch_selection() {
    let (mut workbench, state) = browser();
    workbench.set_catalog(zess_plugin::BindingCatalog::default());
    let compact = concat!(
        "\x1b]1717;1;d;2;2;note.txt\x07\x1b]1717;1;a;2;;note.txt\x07replacement\n",
        "\x1b]1717;1;a;3;;note.txt\x07second addition\n",
        "\x1b]1717;1;a;4;;note.txt\x07third addition\n",
    );
    let decorated = format!("{}{compact}", "decoration\n".repeat(16));
    let preview = |output| git_diff(vec![file("note.txt", REPLACEMENT, Some(output))]);
    publish(&mut workbench, &state, preview(&decorated), true);
    command(&mut workbench, &state, "diff.toggle-selection");
    command(&mut workbench, &state, "diff.goto-last");
    let frame = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(selected(&frame), ["third addition"]);

    command(&mut workbench, &state, "diff.search-forward");
    workbench.paste("replacement", &state).unwrap();
    let frame = workbench.render(&state, 100, 13).unwrap();
    assert_eq!(frame.prompt, "search:replacement");
    assert_eq!(selected(&frame), ["replacement"]);
    publish(&mut workbench, &state, preview(&decorated), false);
    let frame = workbench.render(&state, 100, 13).unwrap();
    assert!(frame.prompt.contains("replacement"));
    assert_eq!(selected(&frame), ["replacement"]);

    workbench.render(&state, 110, 13).unwrap();
    publish(&mut workbench, &state, preview(compact), false);
    let frame = workbench.render(&state, 110, 13).unwrap();
    assert!(frame.prompt.is_empty());
    assert_eq!(selected(&frame), ["third addition"]);
    assert_eq!(
        patch(&mut workbench, &state).rows,
        [PatchRow(9)..=PatchRow(9)]
    );
}

#[test]
fn focusing_a_scrolled_mapped_preview_selects_the_visible_change_block() {
    let (mut workbench, state) = browser();
    let raw = concat!(
        "diff --git a/note.txt b/note.txt\n",
        "--- a/note.txt\n",
        "+++ b/note.txt\n",
        "@@ -1,3 +1,3 @@\n",
        "-old-a\n+new-a\n context\n-old-b\n+new-b\n",
    );
    let rendered = format!(
        "\x1b]1717;1;d;1;1;note.txt\x07\x1b]1717;1;a;1;;note.txt\x07first change\n{}\x1b]1717;1;d;3;3;note.txt\x07\x1b]1717;1;a;3;;note.txt\x07second change\n",
        "decoration\n".repeat(20),
    );
    publish(
        &mut workbench,
        &state,
        git_diff(vec![file("note.txt", raw, Some(&rendered))]),
        false,
    );
    let frame = workbench.render(&state, 100, 10).unwrap();
    for _ in 0..10 {
        mouse(
            &mut workbench,
            &state,
            &frame,
            MouseKind::ScrollDown,
            "first change",
        );
    }
    let frame = workbench.render(&state, 100, 10).unwrap();
    assert_eq!(workbench.pages.scope(), Some("git"));
    assert!(selected(&frame).is_empty());
    let position = hit(&frame, "second change");

    command(&mut workbench, &state, "preview.focus");
    let frame = workbench.render(&state, 100, 10).unwrap();
    assert_eq!(hit(&frame, "second change"), position);
    assert_eq!(selected(&frame), ["second change"]);
    assert_eq!(
        patch(&mut workbench, &state).rows,
        [PatchRow(7)..=PatchRow(7), PatchRow(8)..=PatchRow(8)]
    );
}
