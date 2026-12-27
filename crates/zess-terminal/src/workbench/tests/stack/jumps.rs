use super::*;
use crate::workbench::tests::fixtures::{Terminal, cell, item, row_text, single_selection};
use zess_plugin::{PluginOutput, SearchCursor, SearchMatch, SearchPage, SearchPageUpdate};
use zess_protocol::resource::ResourceEvent;

fn workspace() -> (Workbench, SessionSnapshot) {
    let (mut workbench, mut state) = documents(&[7]);
    for id in [8, 9] {
        let mut buffer = state.buffers[0].clone();
        buffer.id = id;
        buffer.kind = BufferKind::Text {
            path: Some(format!("/project/{id}.rs")),
        };
        state.buffers.push(buffer);
        state.workspace.buffers.push(id);
    }
    workbench.synchronize(&state);
    (workbench, state)
}

fn jump_to(
    workbench: &mut Workbench,
    state: &SessionSnapshot,
    buffer: u64,
    position: Option<usize>,
) {
    let source = workbench.jump_source(workbench.active_pane().unwrap());
    workbench
        .document_location_opened(source, buffer, position, 1, state)
        .unwrap();
}

#[test]
fn jumping_back_restores_the_wrapped_row_visible_before_search_preview() {
    let mut terminal =
        Terminal::document("ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789\nlast\nmore\nend\ntarget");
    terminal.width = 10;
    terminal.height = 6;
    terminal.state.editor_options.scroll_lines = 1;
    terminal.bindings(&[
        ("text", "normal", &["/"], "search-forward"),
        ("global", "prompt", &["Enter"], "prompt.submit"),
        ("global", "normal", &["C-o"], "jump-backward"),
        ("global", "normal", &["C-i"], "jump-forward"),
    ]);

    let first = cell(&terminal.render(), "ABCDEFG");
    terminal.mouse(zess_ui::MouseKind::ScrollDown, first);
    assert_eq!(cell(&terminal.render(), "↪ HIJKL"), first);

    terminal.key("/");
    terminal.key("t");
    terminal.key("a");
    cell(&terminal.render(), "target");
    terminal.key("Enter");
    let target = cell(&terminal.render(), "target");

    terminal.key("C-o");
    assert_eq!(cell(&terminal.render(), "↪ HIJKL"), first);
    assert_eq!(terminal.workbench.documents.position(7, 1), Some((0, 0)));
    terminal.key("C-i");
    assert_eq!(cell(&terminal.render(), "target"), target);
}

#[test]
fn definition_history_keeps_the_viewport_from_before_the_response() {
    let (mut w, mut state) = workspace();
    state.buffers[0].definition_supported = true;
    let pane = w.active_pane().unwrap();
    let text = w.documents.text_for_view(pane).unwrap();
    text.select_at(pane.view_id, 5, false);
    text.render(pane.view_id, 4, 1, true);
    text.scroll_view(pane.view_id, 2, 0);
    let mut effects = Vec::new();
    w.native(
        zess_protocol::GOTO_DEFINITION_COMMAND,
        Value::Null,
        &state,
        &mut effects,
    )
    .unwrap();
    let Some(Effect::DocumentJump { source, .. }) = effects.pop() else {
        panic!("expected a definition request");
    };
    w.documents
        .text_for_view(pane)
        .unwrap()
        .scroll_view(pane.view_id, -4, 0);
    let result = CommandOutcome::DefinitionFound {
        source_buffer_id: 7,
        source_version: 1,
        buffer_id: 8,
        position: 2,
        version: 1,
    };
    w.complete_document_jump(source, &result, &state).unwrap();
    w.apply_document(snapshot(8), &state).unwrap();
    assert_eq!(w.active_pane().unwrap().buffer_id, 8);
    native(&mut w, &state, "jump-backward");
    let restored = w.documents.render(pane, 4, 1, true, None).unwrap();
    assert_eq!(row_text(&restored.rows[0]), "efgh");
    assert_eq!(restored.cursor, Some((1, 0)));
}

#[test]
fn jumping_forward_reopens_a_folded_document_at_its_horizontal_offset() {
    let (mut w, state) = workspace();
    jump_to(&mut w, &state, 8, Some(5));
    w.apply_document(snapshot(8), &state).unwrap();
    let pane = w.active_pane().unwrap();
    w.documents.render(pane, 4, 1, true, None).unwrap();
    w.documents
        .text_for_view(pane)
        .unwrap()
        .scroll_view(1, 2, 0);
    let before = w.documents.render(pane, 4, 1, true, None).unwrap();
    assert_eq!(row_text(&before.rows[0]), "efgh");

    native(&mut w, &state, "jump-backward");
    assert_eq!(buffers(&w, 1), [7]);
    native(&mut w, &state, "jump-forward");
    let pane = w.active_pane().unwrap();
    let after = w.documents.render(pane, 4, 1, true, None).unwrap();
    assert_eq!(row_text(&after.rows[0]), "efgh");
    assert_eq!(after.cursor, Some((1, 0)));
}

#[test]
fn jumping_back_restores_the_top_line_and_keeps_the_cursor_visible_after_resize() {
    let mut terminal =
        Terminal::document("zero\none\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine");
    let pane = terminal.workbench.active_pane().unwrap();
    let documents = &mut terminal.workbench.documents;
    let text = documents.text_for_view(pane).unwrap();
    text.select_at(1, text.rope().line_to_char(5), false);
    text.render(1, 10, 4, true);
    text.select_at(1, text.rope().line_to_char(4), false);
    assert_eq!(text.render(1, 10, 4, true).scroll, 2);

    terminal.native("goto-file-start");
    let first = terminal
        .workbench
        .documents
        .render(pane, 10, 4, true, None)
        .unwrap();
    assert_eq!(first.scroll, 0);
    terminal.native("jump-backward");
    let documents = &mut terminal.workbench.documents;
    let restored = documents.render(pane, 10, 4, true, None).unwrap();
    assert_eq!(restored.scroll, 2);
    assert_eq!(restored.cursor, Some((0, 2)));
    let smaller = documents.render(pane, 10, 2, true, None).unwrap();
    assert_eq!(smaller.scroll, 3);
    assert_eq!(smaller.cursor, Some((0, 1)));
}

#[test]
fn jumping_back_folds_a_temporary_document_only_when_leaving_it() {
    let (mut w, state) = workspace();
    jump_to(&mut w, &state, 8, Some(2));
    w.apply_document(snapshot(8), &state).unwrap();
    jump_to(&mut w, &state, 8, Some(6));
    native(&mut w, &state, "move-right");
    native(&mut w, &state, "jump-backward");
    assert_eq!(buffers(&w, 1), [7, 8]);
    assert_eq!(w.documents.position(8, 1), Some((0, 2)));
    native(&mut w, &state, "jump-backward");
    assert_eq!(buffers(&w, 1), [7]);
    native(&mut w, &state, "jump-forward");
    assert_eq!(buffers(&w, 1), [7, 8]);
    assert_eq!(w.documents.position(8, 1), Some((0, 2)));
    native(&mut w, &state, "jump-forward");
    assert_eq!(w.documents.position(8, 1), Some((0, 7)));
    w.paste("x", &state).unwrap();
    assert!(!w.stack.layers[&1].last().unwrap().temporary);
    w.navigate_jumps(false, 2, &state).unwrap();
    assert_eq!(buffers(&w, 1), [8, 7]);
}

#[test]
fn counted_jumps_restore_the_entire_temporary_chain_and_skip_closed_layers() {
    let (mut w, state) = workspace();
    for id in [8, 9] {
        jump_to(&mut w, &state, id, None);
        w.apply_document(snapshot(id), &state).unwrap();
    }
    assert_eq!(buffers(&w, 1), [7, 8, 9]);
    w.navigate_jumps(false, 2, &state).unwrap();
    assert_eq!(buffers(&w, 1), [7]);
    w.navigate_jumps(true, 2, &state).unwrap();
    assert_eq!(buffers(&w, 1), [7, 8, 9]);
    native(&mut w, &state, "quit");
    native(&mut w, &state, "jump-backward");
    native(&mut w, &state, "jump-forward");
    native(&mut w, &state, "jump-forward");
    assert_eq!(buffers(&w, 1), [7, 8]);
}

#[test]
fn stale_jump_results_preserve_the_forward_branch_until_a_new_jump_lands() {
    let (mut w, state) = workspace();
    jump_to(&mut w, &state, 7, Some(6));
    native(&mut w, &state, "jump-backward");
    jump_to(&mut w, &state, 8, Some(3));
    let DocumentEvent::Snapshot(mut newer) = snapshot(8) else {
        unreachable!()
    };
    newer.version = 2;
    w.apply_document(DocumentEvent::Snapshot(newer), &state)
        .unwrap();
    assert_eq!(buffers(&w, 1), [7]);
    native(&mut w, &state, "jump-forward");
    assert_eq!(w.documents.position(7, 1), Some((0, 6)));
    native(&mut w, &state, "jump-backward");
    jump_to(&mut w, &state, 7, Some(4));
    native(&mut w, &state, "jump-forward");
    assert_eq!(w.documents.position(7, 1), Some((0, 4)));
}

#[test]
fn jumps_map_reversed_ranges_and_primary_through_edits_in_another_pane() {
    use zess_protocol::TextRange;
    let (mut w, state) = workspace();
    w.documents
        .edit(7, 1, |_| Ok(TextEffect::default()))
        .unwrap();
    let mut position = w.documents.view_state(7, 1).unwrap();
    position.ranges = vec![
        TextRange { anchor: 4, head: 2 },
        TextRange { anchor: 6, head: 8 },
    ];
    position.primary = 1;
    w.documents.restore_view(7, 1, &position).unwrap();
    jump_to(&mut w, &state, 7, Some(0));
    w.split_pane(Axis::Vertical, &state).unwrap();
    let second = w.active_pane().unwrap().view_id;
    native(&mut w, &state, "jump-backward");
    assert_eq!(w.documents.position(7, second), Some((0, 0)));
    w.paste("xy", &state).unwrap();
    w.focus_pane(1);
    native(&mut w, &state, "jump-backward");
    let restored = w.documents.view_state(7, 1).unwrap();
    assert_eq!(restored.primary, 1);
    assert_eq!(
        restored.ranges,
        [
            TextRange { anchor: 6, head: 4 },
            TextRange {
                anchor: 8,
                head: 10
            }
        ]
    );
}

const FIRST_PAGE: [&str; 5] = ["alpha", "beta", "charlie", "delta", "echo"];

fn search_results(
    start: Option<SearchCursor>,
    next: Option<SearchCursor>,
    paths: &[&str],
) -> SearchPageUpdate {
    SearchPageUpdate::Ready(SearchPage {
        start,
        next,
        matches: paths
            .iter()
            .map(|&path| SearchMatch {
                path: path.into(),
                line: 0,
                text: "needle".into(),
            })
            .collect(),
    })
}

fn publish_search(terminal: &mut Terminal, generation: u64, update: SearchPageUpdate) {
    let subscription = terminal.workbench.pages.subscription().unwrap();
    terminal
        .workbench
        .apply_resource(
            ResourceUpdate {
                subscription_id: subscription,
                generation,
                cache: zess_protocol::resource::ResourceCacheUpdate::default(),
                kind: ResourceUpdateKind::default(),
                document: None,
                document_scoped: false,
                metadata: None,
                output: PluginOutput {
                    display: Some(zess_ui::Display::default()),
                    workspace_search: Some(update),
                    ..Default::default()
                },
            },
            &terminal.state,
        )
        .unwrap();
}

fn open_search_pages(terminal: &mut Terminal) -> u64 {
    terminal
        .workbench
        .pages
        .open("workspace-search", json!({"pattern":"needle"}));
    let subscription = terminal.workbench.pages.subscription().unwrap();
    let second = SearchCursor {
        path: "gamma".into(),
        line: 0,
    };
    publish_search(
        terminal,
        0,
        search_results(None, Some(second.clone()), &FIRST_PAGE),
    );
    terminal.native("workspace-search.next-page");
    let generation = terminal.last_update(subscription).1.generation;
    publish_search(
        terminal,
        generation,
        search_results(Some(second), None, &["gamma"]),
    );
    terminal.native("workspace-search.previous-page");

    subscription
}

#[test]
fn missing_search_match_does_not_fold_the_open_document() {
    let mut terminal = Terminal::document("source");
    let (_, state) = workspace();
    terminal.state = state;
    let subscription = open_search_pages(&mut terminal);
    let page = terminal.workbench.pages.active_page_id().unwrap();
    terminal
        .workbench
        .apply_page_result(
            page,
            subscription,
            vec![],
            Some(PageDocument {
                buffer_id: 8,
                line: 0,
                fullscreen: false,
            }),
            terminal
                .workbench
                .page_command_origin(subscription, &single_selection("removed:0")),
            &terminal.state,
        )
        .unwrap();
    terminal
        .workbench
        .apply_document(snapshot(8), &terminal.state)
        .unwrap();
    terminal.native("jump-backward");
    assert_eq!(
        terminal
            .workbench
            .active_document(&terminal.state)
            .unwrap()
            .buffer_id,
        8
    );
    assert!(buffers(&terminal.workbench, 1).contains(&8));
}

#[test]
fn list_jumps_restore_the_item_and_viewport_at_command_submission() {
    for search in [false, true] {
        let mut terminal = Terminal::document("source");
        let (_, state) = workspace();
        terminal.state = state;
        terminal.height = 8;
        terminal.state.editor_options.scroll_lines = 1;
        let (subscription, requested) = if search {
            let subscription = open_search_pages(&mut terminal);
            (subscription, "alpha:0")
        } else {
            (
                terminal.open_files(FIRST_PAGE.map(item).into(), vec![]),
                "alpha",
            )
        };
        let page = terminal.workbench.pages.active_page_id().unwrap();
        let first = cell(&terminal.render(), "alpha");
        terminal.mouse(zess_ui::MouseKind::ScrollDown, first);
        assert_eq!(cell(&terminal.render(), "beta").1, first.1);
        assert_eq!(terminal.workbench.pages.primary_item(), Some(requested));
        terminal.native("data.select-all");
        let selection = terminal.active_page().selection;
        assert_eq!(selection.selected.len(), FIRST_PAGE.len());
        let origin = terminal
            .workbench
            .page_command_origin(subscription, &selection);
        if search {
            terminal.native("workspace-search.next-page");
            assert_eq!(terminal.workbench.pages.primary_item(), Some("gamma:0"));
        } else {
            terminal.native("data.move-down");
        }
        assert_ne!(terminal.workbench.pages.primary_item(), Some(requested));
        terminal
            .workbench
            .apply_page_result(
                page,
                subscription,
                vec![],
                Some(PageDocument {
                    buffer_id: 8,
                    line: 0,
                    fullscreen: false,
                }),
                origin,
                &terminal.state,
            )
            .unwrap();
        terminal
            .workbench
            .apply_document(snapshot(8), &terminal.state)
            .unwrap();
        assert_eq!(terminal.workbench.active_pane().unwrap().buffer_id, 8);
        terminal.native("jump-backward");
        assert_eq!(terminal.workbench.pages.active_page_id(), Some(page));
        assert_eq!(terminal.active_page().selection, selection);
        assert_eq!(cell(&terminal.render(), "beta").1, first.1);
        if search {
            assert_ne!(terminal.workbench.pages.subscription(), Some(subscription));
            for update in [
                SearchPageUpdate::Loading,
                search_results(None, None, &FIRST_PAGE),
            ] {
                publish_search(&mut terminal, 0, update);
                assert_eq!(terminal.active_page().selection, selection);
                assert_eq!(cell(&terminal.render(), "beta").1, first.1);
            }
        }
        assert_eq!(buffers(&terminal.workbench, 1).contains(&8), !search);
        terminal.native("jump-forward");
        assert_eq!(
            terminal
                .workbench
                .active_document(&terminal.state)
                .unwrap()
                .buffer_id,
            8
        );
    }
}

#[test]
fn opening_preview_source_restores_the_requested_scroll_and_focus_after_resize() {
    let mut terminal = Terminal::document("source");
    let (_, state) = workspace();
    terminal.state = state;
    terminal.height = 8;
    terminal.state.editor_options.scroll_lines = 1;
    let preview = HostRequest::Preview {
        path: "alpha".into(),
        content: zess_plugin::PreviewContent::Text {
            text: format!(
                "preview 00\npreview 01\npreview 02\n{}",
                "line\n".repeat(12)
            ),
        },
        focus: true,
    };
    let subscription = terminal.open_files(FIRST_PAGE.map(item).into(), vec![preview]);
    let first = cell(&terminal.render(), "preview 00");
    terminal.mouse(zess_ui::MouseKind::ScrollDown, first);
    assert_eq!(cell(&terminal.render(), "preview 01"), first);
    terminal.native("preview.open-source");
    let (event, input) = terminal.last_update(subscription);
    assert!(matches!(event, ResourceEvent::OpenSource { .. }));
    terminal.mouse(zess_ui::MouseKind::ScrollDown, first);
    assert_eq!(cell(&terminal.render(), "preview 02"), first);
    terminal.native("preview.return");
    terminal.height = 10;
    terminal.render();

    terminal
        .workbench
        .apply_resource(
            ResourceUpdate {
                subscription_id: subscription,
                generation: input.generation,
                cache: zess_protocol::resource::ResourceCacheUpdate::default(),
                kind: ResourceUpdateKind::SourceNavigation,
                document: Some(PageDocument {
                    buffer_id: 8,
                    line: 0,
                    fullscreen: false,
                }),
                document_scoped: false,
                metadata: None,
                output: PluginOutput::default(),
            },
            &terminal.state,
        )
        .unwrap();
    terminal
        .workbench
        .apply_document(snapshot(8), &terminal.state)
        .unwrap();
    assert_eq!(terminal.workbench.active_pane().unwrap().buffer_id, 8);
    terminal.native("jump-backward");
    assert_eq!(cell(&terminal.render(), "preview 01"), first);
    assert!(terminal.active_page().preview.unwrap().focused);
}

#[test]
fn folding_and_reopening_a_jump_preserves_layout_redo() {
    let (mut w, state) = workspace();
    w.split_pane(Axis::Vertical, &state).unwrap();
    native(&mut w, &state, "stack.undo");
    jump_to(&mut w, &state, 8, Some(2));
    w.apply_document(snapshot(8), &state).unwrap();
    native(&mut w, &state, "jump-backward");
    native(&mut w, &state, "jump-forward");
    native(&mut w, &state, "stack.redo");
    assert_eq!(w.panes.as_ref().unwrap().panes().len(), 2);
    assert_eq!(buffers(&w, 1), [7, 8]);
}

#[test]
fn fullscreen_file_blocks_new_and_in_flight_workspace_jumps() {
    let (mut w, mut state) = workspace();
    state.buffers[0].definition_supported = true;
    let source = w.active_pane().unwrap();
    native(&mut w, &state, "select-all");
    let commands = ["goto-file", zess_protocol::GOTO_DEFINITION_COMMAND];
    let mut effects = Vec::new();
    for command in commands {
        w.native(command, Value::Null, &state, &mut effects)
            .unwrap();
    }
    let mut requests = effects.into_iter();
    let Some(Effect::DocumentJump {
        source: file_source,
        action: CommandAction::OpenFileReferences { references, .. },
    }) = requests.next()
    else {
        panic!("expected file references");
    };
    assert_eq!(references, ["abcdefghi"]);
    let Some(Effect::DocumentJump {
        source: definition_source,
        action: CommandAction::GotoDefinition { buffer_id: 7, .. },
    }) = requests.next()
    else {
        panic!("expected a definition request");
    };
    assert!(requests.next().is_none());
    let mut effects = Vec::new();

    w.document_location_opened(file_source, 8, Some(2), 1, &state)
        .unwrap();
    assert!(w.open_file_layer(source.buffer_id, &state, VecDeque::new()));
    for command in commands {
        assert!(
            w.native(command, Value::Null, &state, &mut effects)
                .is_err()
        );
    }
    assert!(effects.is_empty());
    w.apply_document(snapshot(8), &state).unwrap();
    w.document_location_opened(definition_source, 8, Some(3), 1, &state)
        .unwrap();
    w.page_document_closed(source.buffer_id);
    assert_eq!(w.active_pane(), Some(source));
    assert_eq!(buffers(&w, 1), [7]);
}

#[test]
fn undoing_a_close_keeps_the_jump_layer_until_redo_closes_it() {
    let (mut w, state) = workspace();
    jump_to(&mut w, &state, 8, Some(2));
    w.apply_document(snapshot(8), &state).unwrap();
    native(&mut w, &state, "quit");
    native(&mut w, &state, "stack.undo");
    assert_eq!(buffers(&w, 1), [7, 8]);
    native(&mut w, &state, "jump-backward");
    assert_eq!(buffers(&w, 1), [8, 7]);
    native(&mut w, &state, "stack.redo");
    native(&mut w, &state, "jump-forward");
    assert_eq!(buffers(&w, 1), [7]);
}
