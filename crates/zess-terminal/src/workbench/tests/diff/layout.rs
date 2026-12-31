use super::*;

#[test]
fn opening_a_worktree_file_from_the_sidebar_keeps_the_sidebar_beside_the_source() {
    let mut terminal = fixtures::Terminal::document("worktree");
    let workbench = &mut terminal.workbench;
    let state = &terminal.state;
    let editor = workbench.active_pane().unwrap();
    let (subscription, _) = open_git_sidebar(workbench, state);
    let page_id = workbench
        .git
        .as_ref()
        .unwrap()
        .pages
        .active_page_id()
        .unwrap();
    let sidebar = workbench.active_pane().unwrap();

    workbench
        .apply_page_result(
            page_id,
            subscription,
            Vec::new(),
            Some(PageDocument {
                buffer_id: editor.buffer_id,
                line: 0,
                fullscreen: false,
            }),
            None,
            state,
        )
        .unwrap();

    assert_eq!(workbench.active_document(state), Some(editor));
    assert!(workbench.git_sidebar_pane(sidebar.view_id));
}

#[test]
fn opening_a_buffer_can_transfer_focus_from_the_sidebar() {
    for focus in [false, true] {
        let state = SessionSnapshot::default();
        let mut workbench = Workbench::default();
        let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
        publish_sidebar(
            &mut workbench,
            &state,
            subscription,
            generation,
            DiffSide::Unstaged,
            &["src/main.rs"],
        );
        assert!(workbench.git_sidebar_focused());
        workbench
            .apply_request(
                HostRequest::OpenBuffer {
                    kind: "git-history".into(),
                    argument: json!({}),
                    focus,
                },
                &state,
            )
            .unwrap();
        assert_eq!(workbench.pages.kind(), Some("git-history"));
        assert_eq!(workbench.git_sidebar_focused(), !focus);
        assert!(workbench.editor_area(100, 18).x > 0);
    }
}

#[test]
fn wide_file_labels_do_not_expand_the_git_sidebar_beyond_a_quarter_of_the_available_width() {
    let state = SessionSnapshot::default();
    let mut workbench = Workbench::default();
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    let path = format!("src/{}.rs", "文".repeat(15));
    publish_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        DiffSide::Unstaged,
        &[&path],
    );

    for (width, expected) in [(100, 24), (50, 12)] {
        let frame = workbench.render(&state, width, 18).unwrap();
        let file_row = frame.rows[1]
            .spans
            .iter()
            .map(|span| span.text.as_str())
            .collect::<String>();
        let (sidebar, _) = file_row.split_once('│').unwrap();
        assert!(sidebar.starts_with("   M 文"));
        assert_eq!(sidebar.width(), expected);
    }
}

#[test]
fn clicking_a_git_directory_toggles_its_children_but_dragging_selects_rows() {
    let state = SessionSnapshot::default();
    let mut workbench = Workbench::default();
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    publish_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        DiffSide::Unstaged,
        &["src/main.rs", "root.rs"],
    );
    let frame = workbench.render(&state, 120, 12).unwrap();
    for kind in [MouseKind::Press, MouseKind::Release] {
        mouse(&mut workbench, &state, &frame, kind, "src");
    }
    let frame = workbench.render(&state, 120, 12).unwrap();
    assert_eq!(hit(&frame, "root.rs").1, hit(&frame, "▸ src").1 + 1);
    assert!(workbench.git_sidebar_focused());

    for kind in [MouseKind::DoubleClick, MouseKind::Release] {
        mouse(&mut workbench, &state, &frame, kind, "▸ src");
    }
    let frame = workbench.render(&state, 120, 12).unwrap();
    assert_eq!(hit(&frame, "main.rs").1, hit(&frame, "▾ src").1 + 1);
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "src");
    for kind in [MouseKind::Drag, MouseKind::Release] {
        mouse(&mut workbench, &state, &frame, kind, "main.rs");
    }
    let pages = &workbench.git.as_ref().unwrap().pages;
    assert_eq!(
        pages.git_sidebar_position().unwrap().selection.selected,
        ["directory:src", "file:src/main.rs"]
    );
}

#[test]
fn git_sidebar_keeps_directory_and_file_colors_across_selection_and_filter_matches() {
    let mut state = SessionSnapshot::default();
    let panel = Some(StyleColor::Indexed(17));
    let selected = Some(StyleColor::Indexed(18));
    let directory = Some(StyleColor::Indexed(19));
    let modified = Some(StyleColor::Indexed(20));
    let matched = Some(StyleColor::Indexed(21));
    for (role, foreground, background) in [
        ("ui.sidebar", None, panel),
        ("selection", None, Some(StyleColor::Indexed(22))),
        ("ui.row.selected", None, selected),
        ("ui.sidebar.directory", directory, None),
        ("modified", modified, None),
        ("ui.match", matched, None),
    ] {
        state.styles.insert(
            role.into(),
            TextStyle {
                foreground,
                background,
                ..TextStyle::default()
            },
        );
    }

    let mut workbench = Workbench::default();
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    publish_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        DiffSide::Unstaged,
        &[
            "目录/src/alpha.rs",
            "目录/src/atom.rs",
            "src/x\ty.rs",
            "src/xy.rs",
        ],
    );
    let frame = workbench.render(&state, 120, 12).unwrap();
    assert_ne!(hit(&frame, "M x\ty.rs").1, hit(&frame, "M xy.rs").1);

    workbench
        .git
        .as_mut()
        .unwrap()
        .pages
        .filter(Some(&PageFilter {
            kind: FilterKind::Plain,
            text: "c/a".into(),
        }));

    let frame = workbench.render(&state, 120, 12).unwrap();
    let style_at = |x, y| {
        let contrast = std::cell::RefCell::default();
        let row =
            crate::TerminalRow::new(Some(&frame.rows[usize::from(y)]), &frame.styles, &contrast);
        row.style(span_at(&frame, x, y))
    };
    for label in ["▾ 目录", "▾ src"] {
        let (x, y) = hit(&frame, label);
        assert_eq!(style_at(x + 2, y).foreground, directory);
        assert_eq!(style_at(x + 2, y).background, panel);
    }
    for (label, background) in [("M alpha.rs", selected), ("M atom.rs", panel)] {
        let (x, y) = hit(&frame, label);
        assert_eq!(style_at(x + 2, y).foreground, matched);
        assert_eq!(style_at(x + 3, y).foreground, modified);
        for column in [x, x + 2, x + 3, x + 20] {
            assert_eq!(style_at(column, y).background, background);
        }
    }
    assert_eq!(style_at(0, 4).background, panel);
}

#[test]
fn commit_navigation_returns_to_the_sidebar_without_finishing_the_editor() {
    let (mut workbench, mut state) = open_two_file_project_diff();
    let previous = workbench.active_pane();
    open_commit_message(&mut workbench, &mut state);
    for edit in [false, true] {
        if edit {
            command(&mut workbench, &state, "insert");
            workbench.paste("pending ", &state).unwrap();
            command(&mut workbench, &state, "escape");
        }
        let effects = command(&mut workbench, &state, "jump-backward");
        assert!(effects.is_empty());
        assert!(workbench.git_sidebar_focused());
        assert_eq!(workbench.active_pane(), previous);
        hit(&workbench.render(&state, 100, 12).unwrap(), "alpha live");
        let layout = workbench.workspace_view(&state).text_panes;
        assert!(
            workbench
                .native("stack.split-right", Value::Null, &state, &mut Vec::new())
                .is_err()
        );
        assert_eq!(workbench.workspace_view(&state).text_panes, layout);
        command(&mut workbench, &state, "jump-forward");
        let frame = workbench.render(&state, 100, 12).unwrap();
        hit(
            &frame,
            if edit {
                "pending Commit subject"
            } else {
                "Commit subject"
            },
        );
    }
    assert!(matches!(
        command(&mut workbench, &state, "quit!").as_slice(),
        [Effect::Command(CommandAction::ClosePageDocument {
            buffer_id: 9,
            force: true
        })]
    ));
}

#[test]
fn writing_and_quitting_a_file_layer_returns_to_the_focused_git_sidebar_after_the_save() {
    let (mut workbench, mut state) = open_two_file_project_diff();
    let previous = workbench.active_pane();
    assert!(workbench.git_sidebar_focused());

    open_commit_message(&mut workbench, &mut state);
    write_and_quit_commit_message(&mut workbench, &state);

    assert!(workbench.git_sidebar_focused());
    assert_eq!(workbench.active_pane(), previous);
    hit(&workbench.render(&state, 100, 12).unwrap(), "alpha live");
}

#[test]
fn window_focus_moves_through_both_diff_sides_between_the_sidebar_and_a_split() {
    let (mut workbench, state) = open_two_file_project_diff();
    command(&mut workbench, &state, "data.move-down");
    command(&mut workbench, &state, "focus-right");
    command(&mut workbench, &state, "move-down");
    let project = workbench.active_pane().unwrap();
    assert_eq!(project.buffer_id, 8);
    command(&mut workbench, &state, "vsplit");
    let split = workbench.active_pane().unwrap();
    assert_ne!(project.view_id, split.view_id);
    workbench.render(&state, 160, 16).unwrap();
    assert!(workbench.active_git_project());
    assert_eq!(workbench.documents.position(8, split.view_id), Some((1, 0)));
    command(&mut workbench, &state, "focus-left");
    assert!(workbench.active_git_baseline().is_some());
    command(&mut workbench, &state, "focus-left");
    assert_eq!(workbench.active_pane(), Some(project));
    assert!(workbench.active_git_project());
    assert!(workbench.active_git_baseline().is_none());
    command(&mut workbench, &state, "focus-left");
    assert!(workbench.active_git_baseline().is_some());
    command(&mut workbench, &state, "focus-left");
    assert!(workbench.git_sidebar_focused());

    command(&mut workbench, &state, "focus-right");
    assert!(workbench.active_git_baseline().is_some());
    command(&mut workbench, &state, "focus-right");
    assert_eq!(workbench.active_document(&state), Some(project));
    assert!(workbench.active_git_baseline().is_none());
    assert_eq!(
        workbench.documents.position(8, project.view_id),
        Some((1, 0))
    );
    command(&mut workbench, &state, "focus-right");
    assert_eq!(workbench.active_pane(), Some(split));

    command(&mut workbench, &state, "git.sidebar.focus");
    command(&mut workbench, &state, "focus-right");
    assert_eq!(workbench.active_document(&state), Some(project));
    assert_eq!(
        workbench.documents.position(8, project.view_id),
        Some((1, 0))
    );
}

#[test]
fn swapping_a_project_diff_with_its_sidebar_keeps_the_comparison_side_and_target() {
    let (mut workbench, state) = open_two_file_project_diff();
    let sidebar = workbench.active_pane().unwrap().view_id;
    command(&mut workbench, &state, "focus-right");
    let project = workbench.active_pane().unwrap();
    assert!(workbench.active_git_baseline().is_none());

    command(&mut workbench, &state, "swap-left");
    let panes = workbench.pane_rectangles(161, 24);
    assert_eq!(panes[0].0, project);
    assert_eq!(panes[1].0.view_id, sidebar);
    assert_eq!(workbench.active_document(&state), Some(project));
    assert!(workbench.active_git_baseline().is_none());

    command(&mut workbench, &state, "git.sidebar.focus");
    command(&mut workbench, &state, "data.move-down");
    let target = project_pane(&workbench);
    assert_eq!((target.view_id, target.buffer_id), (project.view_id, 8));
}

#[test]
fn moving_left_from_a_unified_diff_without_deletions_focuses_the_sidebar() {
    let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
    command(&mut workbench, &state, "git.diff.layout.unified");
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "context\n",
        "added\ncontext\n",
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while !workbench.poll_git_comparison() {
        assert!(
            std::time::Instant::now() < deadline,
            "Git comparison did not finish"
        );
        std::thread::yield_now();
    }
    command(&mut workbench, &state, "focus-right");
    let frame = workbench.render(&state, 100, 12).unwrap();
    hit(&frame, "added");
    assert!(workbench.active_git_project());
    command(&mut workbench, &state, "focus-left");
    assert!(workbench.git_sidebar_focused());
}

#[test]
fn the_git_sidebar_toggle_remains_available_alongside_project_layout_keys() {
    let (mut workbench, state) = open_two_file_project_diff();
    let mut registry = Registry::<()>::default();
    project_diff_bindings(&mut registry);
    registry.register_action(
        "git.sidebar",
        "Toggle Git sidebar",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::Native,
    );
    registry.binding("global", "normal", &["space", "g", "g"], "git.sidebar");
    workbench.set_catalog(registry.binding_catalog());
    command(&mut workbench, &state, "focus-right");
    assert!(workbench.active_git_project());
    for key in ["space", "g", "s"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let split = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&split, "alpha base").1, hit(&split, "alpha live").1);
    for key in ["space", "g", "g"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert_eq!(workbench.panes.as_ref().unwrap().panes().len(), 1);
    assert!(workbench.active_git_project());
}

#[test]
fn opening_git_from_either_empty_scratch_reuses_both_panes() {
    for focus_left in [true, false] {
        let mut terminal = fixtures::Terminal::document("");
        terminal.native("vsplit");
        terminal.render();
        let workbench = &mut terminal.workbench;
        let state = &terminal.state;
        let panes = workbench.panes.as_ref().unwrap().panes();
        let [left, right] = panes.as_slice() else {
            panic!("vsplit should leave two scratch panes");
        };
        if focus_left {
            workbench.focus_pane(left.view_id);
        }

        command(workbench, state, "git.sidebar");
        assert_eq!(workbench.panes.as_ref().unwrap().panes(), panes);
        assert!(workbench.git_sidebar_focused());
        assert_eq!(workbench.active_pane(), Some(*left));
        assert_eq!(project_pane(workbench), *right);
        let diff = workbench.stack_top(right.view_id);

        command(workbench, state, "git.sidebar");
        assert_eq!(workbench.active_document(state), Some(*left));
        command(workbench, state, "git.sidebar");
        assert_eq!(workbench.panes.as_ref().unwrap().panes(), panes);
        assert!(workbench.git_sidebar_focused());
        assert_eq!(workbench.stack_top(right.view_id), diff);

        command(workbench, state, "git.sidebar.focus-editor");
        command(workbench, state, "quit");
        assert_eq!(workbench.active_document(state), Some(*right));
        workbench.focus_pane(left.view_id);
        command(workbench, state, "git.sidebar.focus-editor");
        assert_eq!(workbench.panes.as_ref().unwrap().panes(), panes);
        assert_eq!(workbench.active_pane(), Some(*right));
        assert_eq!(project_pane(workbench), *right);
    }
}

#[test]
fn git_borrows_a_new_scratch_and_keeps_the_file_beneath_it() {
    let (mut workbench, mut state, file) = workbench_with_a_modified_document();
    command(&mut workbench, &state, "vsplit");
    let copy = workbench.active_pane().unwrap();
    let effects = command(&mut workbench, &state, "new");
    let [
        Effect::OpenDocument {
            view_id,
            path: None,
        },
    ] = effects.as_slice()
    else {
        panic!("new should request a scratch in the active pane");
    };
    let scratch = DocumentPane {
        view_id: *view_id,
        buffer_id: 8,
    };
    state.buffers.push(zess_protocol::BufferSummary {
        id: scratch.buffer_id,
        kind: BufferKind::Text { path: None },
        modified: false,
        deleted: false,
        lsp: zess_protocol::LanguageServerCapabilities::default(),
        diagnostics: None,
    });
    workbench.document_opened(scratch.view_id, scratch.buffer_id, &state);
    workbench
        .apply_document(
            DocumentEvent::Snapshot(DocumentSnapshot {
                buffer_id: scratch.buffer_id,
                version: 1,
                text: String::new(),
                path: None,
                language: None,
                modified: false,
                readonly: false,
                history: zess_protocol::document::DocumentHistory::default(),
            }),
            &state,
        )
        .unwrap();
    workbench.render(&state, 120, 20).unwrap();
    command(&mut workbench, &state, "focus-left");

    command(&mut workbench, &state, "git.sidebar");
    assert_eq!(workbench.panes.as_ref().unwrap().panes(), [file, scratch]);
    assert_eq!(project_pane(&workbench), scratch);
    command(&mut workbench, &state, "quit");
    assert_eq!(workbench.active_document(&state), Some(file));
    command(&mut workbench, &state, "focus-right");
    command(&mut workbench, &state, "quit");
    assert_eq!(workbench.active_document(&state), Some(scratch));
    command(&mut workbench, &state, "quit");
    assert_eq!(workbench.active_document(&state), Some(copy));
}

#[test]
fn expanding_a_stacked_diff_moves_it_above_the_adjacent_scratch() {
    let mut terminal = fixtures::Terminal::document("");
    terminal.native("vsplit");
    terminal.render();
    let workbench = &mut terminal.workbench;
    let state = &terminal.state;
    let mut catalog = BindingCatalog::default();
    catalog
        .status
        .view_options
        .insert("git".into(), json!({"split-direction":"left"}));
    workbench.set_catalog(catalog);
    command(workbench, state, "git.sidebar");
    let left = workbench.active_pane().unwrap();
    let right = project_pane(workbench);
    let diff = workbench.stack_top(right.view_id);
    command(workbench, state, "stack.move-right");
    workbench.focus_pane(right.view_id);
    command(workbench, state, "git.sidebar.open");
    assert_eq!(workbench.panes.as_ref().unwrap().panes(), [left, right]);
    assert_eq!(workbench.active_pane(), Some(left));
    assert_eq!(workbench.stack_top(left.view_id), diff);
    command(workbench, state, "quit");
    assert_eq!(workbench.active_document(state), Some(left));
}

#[test]
fn opening_git_leaves_nonempty_or_modified_scratch_panes_visible() {
    for (text, modified) in [("notes", false), ("", true)] {
        let mut terminal = fixtures::Terminal::document(text);
        terminal.state.buffers[0].modified = modified;
        terminal.native("vsplit");
        terminal.render();
        let workbench = &mut terminal.workbench;
        let right = workbench.active_pane().unwrap();
        command(workbench, &terminal.state, "focus-left");
        let left = workbench.active_pane().unwrap();
        command(workbench, &terminal.state, "git.sidebar");
        assert_eq!(project_pane(workbench), left);
        workbench.focus_pane(right.view_id);
        assert_eq!(workbench.active_document(&terminal.state), Some(right));
    }
}

#[test]
fn reopening_git_reveals_the_diff_under_the_stack_manager() {
    let (mut workbench, state) = open_two_file_project_diff();
    command(&mut workbench, &state, "data.move-down");
    command(&mut workbench, &state, "git.sidebar");
    let pane = workbench.active_pane().unwrap();
    let diff = workbench.stack_top(pane.view_id).unwrap();
    command(&mut workbench, &state, "stack.open-manager");
    assert!(!workbench.git_project_visible());

    command(&mut workbench, &state, "git.sidebar");
    assert!(workbench.git_sidebar_focused());
    assert_eq!(workbench.stack_top(pane.view_id), Some(diff));
    assert_eq!(project_pane(&workbench), pane);
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:beta.txt")
    );
    assert!(comparison_reads(&workbench).is_empty());
}

#[test]
fn reopening_a_covered_sidebar_keeps_its_target() {
    let (mut workbench, state) = open_two_file_project_diff();
    let view = workbench.active_pane().unwrap().view_id;
    let sidebar = workbench.stack_top(view).unwrap();
    let diff = project_pane(&workbench);
    command(&mut workbench, &state, "stack.open-manager");
    command(&mut workbench, &state, "git.sidebar");
    assert!(workbench.git_sidebar_focused());
    assert_eq!(workbench.stack_top(view), Some(sidebar));
    command(&mut workbench, &state, "data.move-down");
    assert_eq!(
        project_pane(&workbench),
        DocumentPane {
            buffer_id: 8,
            ..diff
        }
    );
}

#[test]
fn a_pasted_project_diff_keeps_its_own_file_while_the_sidebar_navigates_the_original() {
    let (mut workbench, state) = open_two_file_project_diff();
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    let original = workbench.active_pane().unwrap();
    for action in [
        "stack.open-manager",
        "data.move-down",
        "yank",
        "data.goto-first",
        "paste-before",
        "stack.split-right",
    ] {
        command(&mut workbench, &state, action);
    }
    let copy = workbench.active_pane().unwrap();
    assert_ne!(copy.view_id, original.view_id);
    assert!(workbench.active_git_project());
    command(&mut workbench, &state, "git.sidebar.focus");
    command(&mut workbench, &state, "data.move-down");
    assert!(workbench.git_sidebar_focused());
    let frame = workbench.render(&state, 160, 16).unwrap();
    hit(&frame, "alpha live");
    hit(&frame, "beta live");
    workbench.focus_pane(original.view_id);
    assert_eq!(workbench.active_document(&state).unwrap().buffer_id, 8);
    workbench.focus_pane(copy.view_id);
    assert_eq!(workbench.active_document(&state).unwrap().buffer_id, 7);
    assert!(comparison_reads(&workbench).is_empty());
}

#[test]
fn scrolling_an_inactive_sidebar_only_moves_that_list_and_keeps_one_subscription_size() {
    let (mut workbench, mut state) = open_project_diff_for(&[
        "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p",
    ]);
    state.editor_options.scroll_lines = 2;
    let original = workbench.active_pane().unwrap().view_id;
    command(&mut workbench, &state, "hsplit");
    let copy = workbench.active_pane().unwrap().view_id;
    let width = 100;
    let height = 20;
    workbench.render(&state, width, height).unwrap();
    workbench.pages.take_requests();
    workbench.render(&state, width, height).unwrap();
    assert!(
        !workbench
            .pages
            .take_requests()
            .iter()
            .any(|message| matches!(
                message,
                ClientMessage::Resource {
                    request: ResourceRequest::Update {
                        event: ResourceEvent::Resize,
                        ..
                    }
                }
            ))
    );

    let panes = workbench.pane_rectangles(width, height);
    let area = |id| panes.iter().find(|(pane, _)| pane.view_id == id).unwrap().1;
    let target = area(original);
    assert_ne!(target.height, area(copy).height);
    workbench
        .mouse(
            &MouseEvent {
                kind: MouseKind::ScrollDown,
                column: u16::try_from(target.x).unwrap(),
                row: u16::try_from(target.y).unwrap(),
            },
            &state,
            width,
            height,
        )
        .unwrap();
    assert_eq!(workbench.active_pane().unwrap().view_id, copy);
    let scroll = |workbench: &Workbench| {
        workbench
            .git
            .as_ref()
            .unwrap()
            .pages
            .git_sidebar_position()
            .unwrap()
            .scroll
    };
    assert_eq!(scroll(&workbench), 0);
    workbench.focus_pane(original);
    assert_eq!(scroll(&workbench), 2);
}

#[test]
fn returning_from_a_project_diff_reveals_the_document_and_detaches_the_sidebar() {
    let (mut workbench, state) = open_two_file_project_diff();
    let sidebar = workbench.active_pane().unwrap().view_id;
    command(&mut workbench, &state, "data.move-down");
    command(&mut workbench, &state, "git.sidebar.open");
    let pane = workbench.active_pane().unwrap();
    let layer = workbench.stack_top(pane.view_id).unwrap();
    command(&mut workbench, &state, "preview.return");
    assert_eq!(workbench.stack_layer_view(layer), None);
    assert_eq!(
        workbench.active_pane(),
        Some(DocumentPane {
            buffer_id: 7,
            ..pane
        })
    );
    workbench.focus_pane(sidebar);
    command(&mut workbench, &state, "git.sidebar.open");
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(read.3.path, "beta.txt");
    assert_ne!(workbench.active_pane().unwrap().view_id, pane.view_id);
}

#[test]
fn scrolling_an_inactive_diff_updates_its_sidebar_without_moving_focus() {
    let (mut workbench, state) = open_two_file_project_diff();
    let sidebar = workbench.active_pane().unwrap().view_id;
    let original = project_pane(&workbench);
    command(&mut workbench, &state, "hsplit");
    command(&mut workbench, &state, "data.move-down");
    command(&mut workbench, &state, "git.sidebar.open");
    let focused = workbench.active_pane().unwrap();

    let frame = workbench.render(&state, 160, 16).unwrap();
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::ScrollDown,
        "alpha live",
    );
    assert_eq!(workbench.active_pane(), Some(focused));

    workbench.focus_pane(sidebar);
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:beta.txt")
    );
    command(&mut workbench, &state, "git.sidebar.open");
    assert_eq!(
        workbench.active_document(&state),
        Some(DocumentPane {
            buffer_id: 8,
            view_id: original.view_id,
        })
    );
}

#[test]
fn a_document_visit_does_not_replace_the_diff_cursor_in_the_same_file() {
    let (mut workbench, state) = open_two_file_project_diff();
    command(&mut workbench, &state, "data.move-down");
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    command(&mut workbench, &state, "move-down");
    let pane = workbench.active_document(&state).unwrap();
    assert_eq!(workbench.documents.position(8, pane.view_id), Some((1, 0)));
    workbench.document_opened(pane.view_id, 8, &state);
    assert!(!workbench.active_git_project());
    command(&mut workbench, &state, "goto-file-start");
    assert_eq!(workbench.documents.position(8, pane.view_id), Some((0, 0)));
    command(&mut workbench, &state, "insert");
    workbench.paste("header\n", &state).unwrap();
    command(&mut workbench, &state, "escape");
    command(&mut workbench, &state, "quit");
    assert!(workbench.active_git_project());
    assert_eq!(workbench.documents.position(8, pane.view_id), Some((2, 0)));
}

#[test]
fn configured_directions_place_the_sidebar_and_reopen_the_diff_on_different_axes() {
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    let mut catalog = BindingCatalog::default();
    catalog.status.view_options.insert(
        "git".into(),
        json!({"sidebar-side":"down", "split-direction":"left"}),
    );
    workbench.set_catalog(catalog);
    let state = SessionSnapshot::default();
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    publish_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        DiffSide::Unstaged,
        &["main.rs"],
    );
    let sidebar = workbench.active_pane().unwrap().view_id;
    let area = |workbench: &Workbench| {
        workbench
            .pane_rectangles(100, 24)
            .into_iter()
            .find(|(pane, _)| pane.view_id == sidebar)
            .unwrap()
            .1
    };
    assert!(area(&workbench).y > 0);
    workbench.render(&state, 100, 24).unwrap();
    command(&mut workbench, &state, "stack.move-up");
    command(&mut workbench, &state, "git.sidebar.open");
    assert!(workbench.active_git_project());
    let (_, right) = workbench
        .pane_rectangles(100, 24)
        .into_iter()
        .find(|(pane, _)| workbench.git_sidebar_pane(pane.view_id))
        .unwrap();
    assert_eq!((right.x, right.width), (76, 24));
}

#[test]
fn a_missing_diff_is_rebuilt_opposite_the_sidebar() {
    let (mut workbench, state) = open_two_file_project_diff();
    let mut catalog = BindingCatalog::default();
    catalog.status.view_options.insert(
        "git".into(),
        json!({"sidebar-side":"down","split-direction":"left"}),
    );
    workbench.set_catalog(catalog);
    let sidebar = workbench.active_pane().unwrap().view_id;
    command(&mut workbench, &state, "git.sidebar.open");
    command(&mut workbench, &state, "quit");
    workbench.focus_pane(sidebar);
    command(&mut workbench, &state, "data.move-down");
    assert!(workbench.git_sidebar_focused());
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(read.3.path, "beta.txt");
    publish_project_file(&mut workbench, &state, &read, 8, "base", "live");
    let diff = project_pane(&workbench);
    assert_eq!(diff.buffer_id, 8);
    let panes = workbench.pane_rectangles(160, 40);
    let area = |id| panes.iter().find(|(pane, _)| pane.view_id == id).unwrap().1;
    assert!(area(diff.view_id).y < area(sidebar).y);
    assert_eq!(area(diff.view_id).x, area(sidebar).x);
}

#[test]
fn the_sidebar_reveals_the_original_diff_after_moving_into_its_stack() {
    let (mut workbench, state) = open_two_file_project_diff();
    let diff = workbench
        .stack_top(project_pane(&workbench).view_id)
        .unwrap();
    command(&mut workbench, &state, "stack.move-right");
    assert!(workbench.git_sidebar_focused());
    assert_eq!(workbench.panes.as_ref().unwrap().panes().len(), 1);

    command(&mut workbench, &state, "data.move-down");
    assert!(!workbench.git_project_visible());
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:beta.txt")
    );
    command(&mut workbench, &state, "git.sidebar.open");
    assert_eq!(workbench.panes.as_ref().unwrap().panes().len(), 2);
    assert!(workbench.active_git_project());
    let pane = workbench.active_pane().unwrap();
    assert_eq!(workbench.stack_top(pane.view_id), Some(diff));
    assert_eq!(pane.buffer_id, 8);
    assert!(comparison_reads(&workbench).is_empty());
}

#[test]
fn a_background_diff_load_keeps_its_original_pane_and_the_current_focus() {
    let state = SessionSnapshot::default();
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    workbench.split_pane(Axis::Vertical, &state).unwrap();
    let source = workbench.active_pane().unwrap();
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    workbench.focus_pane(1);
    publish_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        DiffSide::Unstaged,
        &["note.txt"],
    );
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(&mut workbench, &state, &read, 8, "base", "live");
    assert_eq!(
        workbench.active_pane(),
        Some(DocumentPane {
            view_id: 1,
            buffer_id: 7
        })
    );
    assert_eq!(
        project_pane(&workbench),
        DocumentPane {
            view_id: source.view_id,
            buffer_id: 8
        }
    );
}

#[test]
fn closing_the_sidebar_keeps_the_project_diff_subscription_until_the_diff_closes() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt", "beta.txt"]);
    let [alpha] = comparison_reads(&workbench).try_into().unwrap();
    command(&mut workbench, &state, "quit");
    assert!(workbench.active_git_project());
    assert_eq!(workbench.panes.as_ref().unwrap().panes().len(), 1);
    show_project_file(&mut workbench, &state, &alpha, 7, "old", "live");
    let [beta] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(beta.0, alpha.0);
    assert_eq!(beta.3.path, "beta.txt");
    show_project_file(&mut workbench, &state, &beta, 8, "other", "second");
    let mut targets = BTreeSet::new();
    workbench.extend_git_save_targets(&mut targets);
    assert_eq!(targets, BTreeSet::from([7, 8]));
    command(&mut workbench, &state, "git.diff.stage-hunk");
    assert!(matches!(
        workbench.documents.requests().as_slice(),
        [DocumentRequest::Stage { buffer_id: 7, .. }]
    ));
    command(&mut workbench, &state, "quit");
    assert!(!workbench.git_sidebar_subscription(alpha.0));
}

#[test]
fn project_diff_and_sidebar_follow_navigation_in_both_directions() {
    let (mut workbench, state) = open_two_file_project_diff();
    let frame = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&frame, "alpha base").1, hit(&frame, "alpha live").1);
    assert!(hit(&frame, "alpha live").1 < hit(&frame, "beta live").1);
    let (column, row) = hit(&frame, "alpha live");
    assert_eq!(span_at(&frame, column, row).style, "selection");
    assert_inline_diff(&frame, "alpha ", "base", "diff.deleted");
    assert_inline_diff(&frame, "alpha ", "live", "diff.added");
    for key in ":git.diff.layout.unified".chars() {
        workbench.key(&key.to_string(), &state, 100).unwrap();
    }
    workbench.key("Enter", &state, 100).unwrap();
    assert!(!workbench.editor.prompt_active());
    assert!(workbench.git_sidebar_focused());
    let unified = workbench.render(&state, 100, 12).unwrap();
    assert!(hit(&unified, "alpha base").1 < hit(&unified, "alpha live").1);
    assert_inline_diff(&unified, "alpha ", "base", "diff.deleted");
    assert_inline_diff(&unified, "alpha ", "live", "diff.added");
    for key in ["space", "g", "s"] {
        assert!(workbench.key(key, &state, 100).unwrap().is_empty());
    }
    let split = workbench.render(&state, 100, 12).unwrap();
    let (before_column, before_row) = hit(&split, "alpha base");
    let (after_column, after_row) = hit(&split, "alpha live");
    assert_eq!(before_row, after_row);
    assert!(before_column < after_column);
    assert_inline_diff(&split, "alpha ", "base", "diff.deleted");
    assert_inline_diff(&split, "alpha ", "live", "diff.added");
    for key in ["space", "g", "s"] {
        assert!(workbench.key(key, &state, 100).unwrap().is_empty());
    }
    let split = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&split, "alpha base"), (before_column, before_row));
    assert_eq!(hit(&split, "alpha live"), (after_column, after_row));
    for key in ["space", "g", "v"] {
        assert!(workbench.key(key, &state, 100).unwrap().is_empty());
    }
    let unified = workbench.render(&state, 100, 12).unwrap();
    assert!(hit(&unified, "alpha base").1 < hit(&unified, "alpha live").1);
    command(&mut workbench, &state, "data.move-down");
    assert!(workbench.git_sidebar_focused());
    assert_eq!(project_pane(&workbench).buffer_id, 8);
    let frame = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&frame, "beta live").1, 2);
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "alpha.txt",
    );
    assert!(workbench.git_sidebar_focused());
    assert_eq!(project_pane(&workbench).buffer_id, 7);
    command(&mut workbench, &state, "focus-right");

    let frame = workbench.render(&state, 100, 12).unwrap();
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::ScrollDown,
        "alpha live",
    );
    assert!(!workbench.git_sidebar_focused());
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:beta.txt")
    );
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 8);
    assert!(comparison_reads(&workbench).is_empty());
    assert!(workbench.documents.requests().is_empty());

    assert!(workbench.active_git_baseline().is_some());
    assert!(workbench.key("j", &state, 100).unwrap().is_empty());
    command(&mut workbench, &state, "git.diff.stage-hunk");
    assert!(matches!(
        workbench.documents.requests().as_slice(),
        [DocumentRequest::Stage { buffer_id: 8, request, .. }]
            if request.changes == [zess_git::LineChange { original: 0..1, modified: 0..2 }]
    ));
    command(&mut workbench, &state, "move-up");
    assert!(workbench.active_git_baseline().is_some());
    command(&mut workbench, &state, "move-up");
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:alpha.txt")
    );
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 7);
    workbench.render(&state, 100, 12).unwrap();
    command(&mut workbench, &state, "page-half-down");
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:beta.txt")
    );
}

#[test]
fn closing_a_project_outline_in_its_own_stack_closes_the_pane() {
    let (mut workbench, state) = open_two_file_project_diff();
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    let panes = workbench.panes.as_ref().unwrap().panes();
    command(&mut workbench, &state, "git.project-diff.symbols");
    command(&mut workbench, &state, "stack.split-right");
    assert!(workbench.pages.has_multi_buffer_outline());
    assert_eq!(
        workbench.panes.as_ref().unwrap().panes().len(),
        panes.len() + 1
    );

    command(&mut workbench, &state, "git.project-diff.symbols.close");
    assert_eq!(workbench.panes.as_ref().unwrap().panes(), panes);
}

#[test]
fn opening_the_outline_from_a_project_file_includes_symbols_from_other_files() {
    let (mut workbench, state) = open_two_file_project_diff();
    command(&mut workbench, &state, "data.move-down");
    assert_eq!(project_pane(&workbench).buffer_id, 8);
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    for key in ["space", "o"] {
        assert!(workbench.key(key, &state, 100).unwrap().is_empty());
    }
    assert_eq!(workbench.pages.kind(), Some("outline"));
    let (subscription, targets) = workbench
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
        .unwrap();
    assert_eq!(
        targets
            .iter()
            .map(|(_, target)| target.path.as_str())
            .collect::<Vec<_>>(),
        ["alpha.txt", "beta.txt"]
    );
    let symbols = targets
        .into_iter()
        .flat_map(|(side, target)| {
            [("parent", 0), ("child", 1)].map(|(name, depth)| ProjectSymbol {
                side,
                target: target.clone(),
                source: zess_plugin::SymbolSourceFingerprint([1; 16]),
                symbol: zess_plugin::OutlineSymbol {
                    id: name.into(),
                    name: name.into(),
                    kind: "item".into(),
                    line: depth,
                    column: 0,
                    depth,
                },
            })
        })
        .collect();
    publish_git_update(
        &mut workbench,
        &state,
        subscription,
        0,
        ResourceUpdateKind::ProjectSymbols(symbols),
        Vec::new(),
        None,
    );
    assert!(workbench.key("Tab", &state, 100).unwrap().is_empty());
    let frame = workbench.render(&state, 100, 12).unwrap();
    hit(&frame, "alpha.txt:1  item parent");
    hit(&frame, "beta.txt:2  item child");
    assert!(!frame.rows.iter().any(|row| {
        row.spans
            .iter()
            .map(|span| span.text.as_str())
            .collect::<String>()
            .contains("alpha.txt:2")
    }));
    assert!(workbench.key("Enter", &state, 100).unwrap().is_empty());
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(read.3.path, "alpha.txt");
}

#[test]
fn project_diff_navigates_syntax_objects_on_the_focused_source_side() {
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
        &["note.rs"],
    );
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_comparison(
        &mut workbench,
        &state,
        &read,
        8,
        GitComparison::Unstaged {
            target: read.3.clone(),
            baseline: index_snapshot(&read.3.path, &"a".repeat(40), "\nfn previous() {}\n"),
        },
    );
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
                text: "\nfn current() {}\n".into(),
                history: zess_protocol::document::DocumentHistory::default(),
            }),
            &state,
        )
        .unwrap();
    workbench.render(&state, 100, 12).unwrap();

    for (direction, baseline, expected) in [
        ("focus-right", false, "fn current() {}"),
        ("focus-left", true, "fn previous() {}"),
    ] {
        command(&mut workbench, &state, direction);
        assert_eq!(workbench.active_git_baseline().is_some(), baseline);
        command(&mut workbench, &state, "goto-file-start");
        command(&mut workbench, &state, "goto-next-function");
        command(&mut workbench, &state, "yank");
        let mut document = workbench.documents.draft("");
        document.execute(1, TextCommand::PasteBefore).unwrap();
        assert_eq!(document.text(), expected);
    }
}

#[test]
fn project_diff_text_object_hints_follow_the_focused_source_side() {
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
        DiffSide::Unstaged,
        &["note.txt"],
    );
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(&mut workbench, &state, &read, 8, "before\n", "after\n");
    for (direction, side) in [("focus-right", "after"), ("focus-left", "before")] {
        command(&mut workbench, &state, direction);
        for key in ["m", "i"] {
            workbench.key(key, &state, 100).unwrap();
        }
        let frame = workbench.render(&state, 100, 12).unwrap();
        assert!(frame.prompt.is_empty());
        hit(&frame, "Match inside");

        for key in ["w", "y"] {
            workbench.key(key, &state, 100).unwrap();
        }
        let mut document = workbench.documents.draft("");
        document.execute(1, TextCommand::PasteBefore).unwrap();
        assert_eq!(document.text(), side);
        assert!(
            !workbench
                .render(&state, 100, 12)
                .unwrap()
                .rows
                .iter()
                .flat_map(|row| &row.spans)
                .any(|span| span.text.trim() == "Match inside")
        );
    }
}

#[test]
fn project_diff_uses_escape_for_editor_modes_and_quit_for_the_comparison() {
    let state = SessionSnapshot::default();
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    modal_diff_bindings(&mut workbench);
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    publish_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        DiffSide::Unstaged,
        &["note.txt"],
    );
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(&mut workbench, &state, &read, 8, "base\n", "live\n");
    command(&mut workbench, &state, "focus-right");

    for (key, mode) in [
        ("i", "insert"),
        ("!", "insert"),
        ("Esc", "normal"),
        ("v", "select"),
        ("Esc", "normal"),
        ("Esc", "normal"),
    ] {
        workbench.key(key, &state, 100).unwrap();
        assert!(workbench.active_git_comparison());
        assert_eq!(workbench.documents.mode(8, 1), Some(mode));
        let frame = workbench.render(&state, 100, 12).unwrap();
        assert!(frame.cursor.is_some());
        assert_eq!(frame.cursor_shape, zess_ui::CursorShape::for_mode(mode));
    }
    assert_eq!(workbench.documents.text(8).unwrap().text(), "!live\n");

    command(&mut workbench, &state, "focus-left");
    let effects = workbench.key("i", &state, 100).unwrap();
    assert!(effects.iter().any(
        |effect| matches!(effect, Effect::Notice(message) if message == "buffer is read-only"),
    ));
    for key in ["Esc", ":", "Esc"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert!(workbench.active_git_comparison());
    assert!(!workbench.editor.prompt_active());
    assert_eq!(workbench.active_git_baseline().unwrap().0.text(), "base\n");

    workbench.key(":", &state, 100).unwrap();
    workbench.key("q", &state, 100).unwrap();
    assert!(workbench.key("Enter", &state, 100).is_err());
    assert!(workbench.active_git_comparison());
    assert_eq!(workbench.documents.text(8).unwrap().text(), "!live\n");

    let actions = command(&mut workbench, &state, "quit!");
    assert!(matches!(
        actions.as_slice(),
        [Effect::Command(CommandAction::DiscardDocument {
            buffer_id: 8
        })]
    ));
    assert!(!workbench.active_git_comparison());
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 7);

    command(&mut workbench, &state, "git.diff");
    assert!(workbench.active_git_comparison());
    assert!(workbench.active_document(&state).is_none());
    for key in [":", "q", "Enter"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert!(!workbench.active_git_comparison());
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 7);
}

#[test]
fn escape_ends_a_raw_diff_range_and_quit_returns_to_the_browser() {
    let (mut workbench, state) = browser();
    modal_diff_bindings(&mut workbench);
    publish(
        &mut workbench,
        &state,
        PreviewContent::Diff {
            text: concat!(
                "diff --git a/note.txt b/note.txt\n--- a/note.txt\n+++ b/note.txt\n",
                "@@ -1 +1 @@\n-before\n+after\n",
            )
            .into(),
        },
        true,
    );
    command(&mut workbench, &state, "diff.range-selection");
    command(&mut workbench, &state, "diff.move-next");
    let frame = workbench.render(&state, 100, 18).unwrap();
    assert_eq!(selected(&frame), ["-before", "+after"]);
    for _ in 0..2 {
        workbench.key("Esc", &state, 100).unwrap();
        assert_eq!(workbench.pages.kind(), Some("diff"));
        let frame = workbench.render(&state, 100, 18).unwrap();
        assert_eq!(selected(&frame), ["+after"]);
    }
    for key in [":", "q", "Enter"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert_eq!(workbench.pages.kind(), Some("review"));
}

#[test]
fn a_late_file_comparison_does_not_replace_a_new_document_visit() {
    let (mut workbench, mut state, pane) = workbench_with_a_modified_document();
    command(&mut workbench, &state, "git.diff");
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    state.buffers.push(zess_protocol::BufferSummary {
        id: 8,
        kind: BufferKind::Text {
            path: Some("/repo/other.txt".into()),
        },
        modified: false,
        deleted: false,
        lsp: zess_protocol::LanguageServerCapabilities::default(),
        diagnostics: None,
    });
    workbench.document_opened(pane.view_id, 8, &state);
    publish_comparison(
        &mut workbench,
        &state,
        &read,
        pane.buffer_id,
        GitComparison::Unstaged {
            target: read.3.clone(),
            baseline: index_snapshot("note.txt", "index", "old"),
        },
    );
    assert_eq!(
        workbench.active_document(&state),
        Some(DocumentPane {
            buffer_id: 8,
            ..pane
        })
    );
    assert!(!workbench.active_git_comparison());
    assert!(!workbench.git_sidebar_subscription(read.0));
}

#[test]
fn escape_leaves_selection_mode_before_closing_only_the_focused_sidebar() {
    let (mut workbench, state) = open_project_diff_for(&["alpha", "beta"]);
    let original = workbench.active_pane().unwrap().view_id;
    let subscription = workbench.git.as_ref().unwrap().pages.subscription();
    command(&mut workbench, &state, "hsplit");
    let copy = workbench.active_pane().unwrap().view_id;
    command(&mut workbench, &state, "data.select-mode");
    workbench.focus_pane(original);
    assert_eq!(workbench.key_context(&state).mode, ModeId::NORMAL);
    workbench.focus_pane(copy);
    assert_eq!(workbench.key_context(&state).mode, ModeId::SELECT);

    command(&mut workbench, &state, "data.escape");
    assert!(workbench.git_sidebar_pane(copy));
    assert_eq!(workbench.key_context(&state).mode, ModeId::NORMAL);
    command(&mut workbench, &state, "data.escape");
    assert!(!workbench.git_sidebar_pane(copy));
    assert!(workbench.git_sidebar_pane(original));
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.subscription(),
        subscription
    );
}

#[test]
fn enter_focuses_the_selected_file_and_quit_keeps_the_sidebar() {
    let (mut workbench, state) = open_two_file_project_diff();
    let mut registry = Registry::<()>::default();
    registry.register_action(
        "data.move-down",
        "Next item",
        zess_plugin::CommandScope::focused(&["data"]),
        CommandImplementation::Native,
    );
    registry.binding("data", "normal", &["j"], "data.move-down");
    registry.command(
        "git.sidebar.open",
        "Open file",
        zess_plugin::CommandScope::focused(&["git-sidebar"]),
        HostRequest::Action {
            name: "git.sidebar.open".into(),
            argument: Value::Null,
        },
    );
    registry.binding("git-sidebar", "normal", &["Enter"], "git.sidebar.open");
    workbench.set_catalog(registry.binding_catalog());
    let sidebar = workbench.active_pane().unwrap().view_id;
    workbench.key("j", &state, 100).unwrap();
    assert!(workbench.git_sidebar_focused());
    assert_eq!(project_pane(&workbench).buffer_id, 8);
    workbench.key("Enter", &state, 100).unwrap();
    assert!(workbench.active_git_project());
    assert_eq!(workbench.active_document(&state).unwrap().buffer_id, 8);
    modal_diff_bindings(&mut workbench);
    for key in [":", "q", "Enter"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert!(!workbench.git_project_visible());
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 7);
    assert!(workbench.git_sidebar_pane(sidebar));
}
