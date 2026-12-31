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
    state.buffers[0].language.definition = true;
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

fn search_request(terminal: &mut Terminal, expected: Option<&SearchCursor>) -> u64 {
    use zess_protocol::{
        ClientMessage,
        resource::{ResourceRequest, ResultLocations},
    };
    let mut requests = terminal
        .workbench
        .pages
        .take_requests()
        .into_iter()
        .filter_map(|message| {
            if let ClientMessage::Resource {
                request:
                    ResourceRequest::ResolveResults {
                        request_id,
                        locations: ResultLocations::Search { pattern, start },
                    },
            } = message
            {
                assert_eq!(pattern, "abc");
                assert_eq!(start.as_ref(), expected);
                Some(request_id)
            } else {
                None
            }
        });
    let id = requests.next().unwrap();
    assert!(requests.next().is_none());
    id
}

fn resolve_search_page(
    terminal: &mut Terminal,
    request_id: u64,
    files: &[u64],
    next: Option<SearchCursor>,
) {
    let documents = files
        .iter()
        .map(|&buffer_id| zess_protocol::DocumentRanges {
            buffer_id,
            modified_before_edit: terminal
                .workbench
                .documents
                .modified(buffer_id)
                .unwrap_or(false),
            version: terminal
                .workbench
                .documents
                .synchronized_version(buffer_id)
                .unwrap_or(1),
            ranges: std::iter::once(0..3).collect(),
        })
        .collect();
    let matches = files
        .iter()
        .map(|id| SearchMatch {
            path: format!("{id}.rs"),
            line: 0,
            ranges: std::iter::once(0..3).collect(),
            text: "abcdefghi".into(),
        })
        .collect();
    terminal
        .workbench
        .apply_resource(
            ResourceUpdate {
                subscription_id: request_id,
                generation: 0,
                cache: Default::default(),
                kind: ResourceUpdateKind::ResultDocuments {
                    request_id,
                    outcome: Ok(documents),
                    next: Some(zess_protocol::resource::ResultCursor::Search { next, matches }),
                },
                document: None,
                document_scoped: false,
                metadata: None,
                output: PluginOutput::default(),
            },
            &terminal.state,
        )
        .unwrap();
}

#[test]
fn write_quit_waits_for_the_edited_document_hidden_by_a_search_filter() {
    use zess_protocol::document::DocumentRequest;

    let mut terminal = Terminal::document("source");
    let (_, state) = workspace();
    terminal.state = state;
    terminal.bindings(&[
        ("filter-list", "normal", &["/"], "data.filter"),
        ("global", "prompt", &["Enter"], "prompt.submit"),
        ("text", "normal", &["g", "l"], "goto-line-end"),
        ("text", "normal", &["d"], "delete"),
    ]);
    terminal
        .workbench
        .start_workspace_search("abc".into())
        .unwrap();
    let request = search_request(&mut terminal, None);
    resolve_search_page(&mut terminal, request, &[8, 9], None);
    let layer = terminal.workbench.active_search_layer().unwrap();
    terminal.workbench.documents.requests();
    for id in [8, 9] {
        terminal
            .workbench
            .apply_document(snapshot(id), &terminal.state)
            .unwrap();
    }
    for key in ["g", "l", "d"] {
        terminal.key(key);
    }
    let w = &mut terminal.workbench;
    assert_eq!(w.documents.text(8).unwrap().text(), "abcdefgh");
    loop {
        let requests = w.documents.requests();
        let (sequence, version) = match requests.as_slice() {
            [] => break,
            [
                DocumentRequest::Edit {
                    buffer_id: 8,
                    sequence,
                    base_version,
                    ..
                },
            ]
            | [
                DocumentRequest::History {
                    buffer_id: 8,
                    sequence,
                    base_version,
                    ..
                },
            ] => (*sequence, *base_version + 1),
            _ => panic!("only the first search document was edited"),
        };
        w.apply_document(
            DocumentEvent::Applied {
                buffer_id: 8,
                sequence,
                version,
                modified: true,
            },
            &terminal.state,
        )
        .unwrap();
    }

    terminal.key("/");
    let request = search_request(&mut terminal, None);
    resolve_search_page(&mut terminal, request, &[8, 9], None);
    cell(&terminal.render(), "[unsaved before edit]");
    terminal.key("9");
    terminal.key("Enter");
    let w = &mut terminal.workbench;
    assert_eq!(w.excerpt_document(layer).unwrap().buffer_id, 9);
    assert!(
        w.native("quit", Value::Null, &terminal.state, &mut Vec::new())
            .is_err()
    );
    native(w, &terminal.state, "write-quit");
    let requests = w.documents.requests();
    let [
        DocumentRequest::Save {
            buffer_id: 8,
            sequence,
            version,
            path: None,
        },
    ] = requests.as_slice()
    else {
        panic!("the hidden edit requires a save before the results layer can close");
    };
    assert_eq!(w.active_search_layer(), Some(layer));
    w.apply_document(
        DocumentEvent::Saved {
            buffer_id: 8,
            sequence: *sequence,
            version: *version + 1,
        },
        &terminal.state,
    )
    .unwrap();
    assert!(matches!(
        w.active_surface(),
        PaneSurface::Document { buffer_id: 7 }
    ));
}

#[test]
fn workspace_search_filters_and_pages_in_place_then_jumps_back_to_the_origin() {
    let mut terminal = Terminal::document("source");
    let (_, state) = workspace();
    terminal.state = state;
    terminal.bindings(&[
        ("global", "normal", &["space", "/"], "workspace.search.open"),
        ("filter-list", "normal", &["/"], "data.filter"),
        ("global", "prompt", &["Enter"], "prompt.submit"),
        ("global", "prompt", &["Esc"], "prompt.cancel"),
        (
            "project-results",
            "normal",
            &["]", "s"],
            "project-results.next-page",
        ),
        (
            "project-results",
            "normal",
            &["[", "s"],
            "project-results.previous-page",
        ),
        ("global", "normal", &["C-o"], "jump-backward"),
    ]);
    for key in ["space", "/", "a", "b", "c", "Enter"] {
        terminal.key(key);
    }
    let request = search_request(&mut terminal, None);
    let cursor = SearchCursor {
        path: "9.rs".into(),
        line: 0,
        column: None,
    };
    resolve_search_page(&mut terminal, request, &[8], Some(cursor.clone()));
    terminal
        .workbench
        .apply_document(snapshot(8), &terminal.state)
        .unwrap();
    let layer = terminal.workbench.active_search_layer().unwrap();
    let active_result = |terminal: &Terminal| {
        assert_eq!(terminal.workbench.active_search_layer(), Some(layer));
        terminal
            .workbench
            .excerpt_document(layer)
            .unwrap()
            .buffer_id
    };
    assert_eq!(active_result(&terminal), 8);
    for key in ["]", "s"] {
        terminal.key(key);
    }
    let request = search_request(&mut terminal, Some(&cursor));
    resolve_search_page(&mut terminal, request, &[9], None);
    terminal
        .workbench
        .apply_document(snapshot(9), &terminal.state)
        .unwrap();
    assert_eq!(active_result(&terminal), 9);
    terminal.key("/");
    terminal.key("8");
    cell(&terminal.render(), "No matches");
    assert_eq!(terminal.workbench.stack_documents(), BTreeSet::from([7, 9]));
    terminal.key("Esc");
    assert_eq!(active_result(&terminal), 9);
    for key in ["[", "s"] {
        terminal.key(key);
    }
    assert_eq!(active_result(&terminal), 8);
    for key in ["]", "s"] {
        terminal.key(key);
    }
    assert_eq!(active_result(&terminal), 9);
    assert!(
        !terminal
            .workbench
            .pages
            .take_requests()
            .iter()
            .any(|message| matches!(
                message,
                zess_protocol::ClientMessage::Resource {
                    request: zess_protocol::resource::ResourceRequest::ResolveResults { .. }
                }
            ))
    );
    terminal.key("C-o");
    assert!(matches!(
        terminal.workbench.active_surface(),
        PaneSurface::Document { buffer_id: 7 }
    ));
}

#[test]
fn cancelling_workspace_search_filter_keeps_the_previous_match_in_jump_history() {
    for input in [&[][..], &["8", "."][..]] {
        let mut terminal = Terminal::document("source");
        let (_, state) = workspace();
        terminal.state = state;
        terminal.height = 5;
        terminal.bindings(&[
            ("global", "normal", &["space", "/"], "workspace.search.open"),
            ("project-results", "normal", &["}"], "project-results.next"),
            ("filter-list", "normal", &["/"], "data.filter"),
            ("global", "prompt", &["Enter"], "prompt.submit"),
            ("global", "prompt", &["Esc"], "prompt.cancel"),
            ("global", "normal", &["C-o"], "jump-backward"),
        ]);
        for key in ["space", "/", "a", "b", "c", "Enter"] {
            terminal.key(key);
        }
        let request = search_request(&mut terminal, None);
        resolve_search_page(&mut terminal, request, &[8, 9], None);
        for id in [8, 9] {
            terminal
                .workbench
                .apply_document(snapshot(id), &terminal.state)
                .unwrap();
        }
        let layer = terminal.workbench.active_search_layer().unwrap();
        terminal.render();
        terminal.key("}");
        let before = terminal.render();
        assert_eq!(
            terminal
                .workbench
                .excerpt_document(layer)
                .unwrap()
                .buffer_id,
            9
        );
        terminal.key("/");
        for key in input {
            terminal.key(key);
            assert_eq!(
                terminal
                    .workbench
                    .excerpt_document(layer)
                    .unwrap()
                    .buffer_id,
                8
            );
        }
        terminal.key("Esc");
        let after = terminal.render();
        assert_eq!(
            after.rows.iter().map(row_text).collect::<Vec<_>>(),
            before.rows.iter().map(row_text).collect::<Vec<_>>()
        );
        assert_eq!(
            terminal
                .workbench
                .excerpt_document(layer)
                .unwrap()
                .buffer_id,
            9
        );
        terminal.key("C-o");
        assert_eq!(terminal.workbench.active_search_layer(), Some(layer));
        assert_eq!(
            terminal
                .workbench
                .excerpt_document(layer)
                .unwrap()
                .buffer_id,
            8
        );
    }
}

#[test]
fn workspace_search_reloads_a_temporary_document_after_leaving_its_page() {
    let mut terminal = Terminal::document("source");
    terminal
        .workbench
        .start_workspace_search("abc".into())
        .unwrap();
    let request = search_request(&mut terminal, None);
    let cursor = SearchCursor {
        path: "9.rs".into(),
        line: 0,
        column: None,
    };
    resolve_search_page(&mut terminal, request, &[8], Some(cursor.clone()));
    terminal
        .workbench
        .apply_document(snapshot(8), &terminal.state)
        .unwrap();
    terminal.native("project-results.next-page");
    let next = search_request(&mut terminal, Some(&cursor));
    resolve_search_page(&mut terminal, next, &[9], None);
    assert_eq!(terminal.workbench.stack_documents(), BTreeSet::from([7, 9]));

    // The server can release buffer 8 before the client receives its removal.
    terminal.native("project-results.previous-page");
    let previous = search_request(&mut terminal, None);
    resolve_search_page(&mut terminal, previous, &[10], Some(cursor));
    assert_eq!(
        terminal.workbench.stack_documents(),
        BTreeSet::from([7, 10])
    );
}

#[test]
fn a_late_page_cannot_replace_a_refreshed_workspace_search() {
    let mut terminal = Terminal::document("source");
    let (_, state) = workspace();
    terminal.state = state;
    terminal
        .workbench
        .start_workspace_search("abc".into())
        .unwrap();
    let request = search_request(&mut terminal, None);
    let cursor = SearchCursor {
        path: "9.rs".into(),
        line: 0,
        column: None,
    };
    resolve_search_page(&mut terminal, request, &[8], Some(cursor.clone()));
    let layer = terminal.workbench.active_search_layer().unwrap();

    terminal.native("project-results.next-page");
    let stale = search_request(&mut terminal, Some(&cursor));
    terminal.native("data.refresh");
    let refresh = search_request(&mut terminal, None);
    resolve_search_page(&mut terminal, refresh, &[], None);
    resolve_search_page(&mut terminal, stale, &[9], None);

    terminal.width = 20;
    assert_eq!(terminal.workbench.active_search_layer(), Some(layer));
    cell(&terminal.render(), "No matches");
    terminal.native("workspace.search.close");
    assert!(matches!(
        terminal.workbench.active_surface(),
        PaneSurface::Document { buffer_id: 7 }
    ));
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
                ranges: std::iter::once(0..6).collect(),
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
        column: None,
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
    state.buffers[0].language.definition = true;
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

fn open_history(terminal: &mut Terminal) {
    terminal
        .workbench
        .apply_request(
            HostRequest::OpenBuffer {
                focus: true,
                kind: "git-history".into(),
                argument: json!({}),
            },
            &terminal.state,
        )
        .unwrap();
}

fn publish_history(terminal: &mut Terminal, rows: &[&str], requests: Vec<HostRequest>) {
    let subscription_id = terminal.workbench.pages.subscription().unwrap();
    terminal
        .workbench
        .apply_resource(
            ResourceUpdate {
                subscription_id,
                generation: 0,
                cache: zess_protocol::resource::ResourceCacheUpdate::default(),
                kind: ResourceUpdateKind::default(),
                document: None,
                document_scoped: false,
                metadata: None,
                output: PluginOutput {
                    display: Some(zess_ui::Display {
                        rows: rows.iter().map(|id| item(id)).collect(),
                        ..Default::default()
                    }),
                    selection: Some(single_selection(rows[0])),
                    requests,
                    ..Default::default()
                },
            },
            &terminal.state,
        )
        .unwrap();
}

#[test]
fn history_jumps_restore_the_file_list_then_the_requested_commit_then_the_previous_page() {
    let mut terminal = Terminal::document("source");
    terminal.bindings(&[
        ("global", "normal", &["C-o"], "jump-backward"),
        ("global", "normal", &["C-i"], "jump-forward"),
    ]);
    terminal.open_files(vec![item("original")], vec![]);
    let previous = terminal.active_page().page_id;
    open_history(&mut terminal);
    publish_history(&mut terminal, &["one", "two"], vec![]);
    let commits = terminal.active_page().page_id;
    let subscription = terminal.workbench.pages.subscription().unwrap();
    let origin = terminal
        .workbench
        .page_command_origin(subscription, &single_selection("one"));
    terminal.native("data.move-down");
    assert_eq!(terminal.workbench.pages.primary_item(), Some("two"));
    terminal
        .workbench
        .apply_page_result(
            commits,
            subscription,
            vec![Navigation::Push {
                focus: false,
                kind: "git-commit-files".into(),
                argument: json!({"commit": "one"}),
            }],
            None,
            origin,
            &terminal.state,
        )
        .unwrap()
        .unwrap();
    let files = terminal.active_page().page_id;
    let preview = || HostRequest::Preview {
        path: "file".into(),
        content: zess_plugin::PreviewContent::Text {
            text: "historical".into(),
        },
        focus: true,
    };
    publish_history(&mut terminal, &["file"], vec![preview()]);
    assert!(terminal.active_page().preview.unwrap().focused);

    terminal.key("C-o");
    publish_history(&mut terminal, &["file"], vec![preview()]);
    assert_eq!(terminal.active_page().page_id, files);
    assert!(!terminal.active_page().preview.unwrap().focused);
    terminal.key("C-o");
    assert_eq!(terminal.active_page().page_id, commits);
    assert_eq!(terminal.workbench.pages.primary_item(), Some("one"));
    terminal.key("C-o");
    assert_eq!(terminal.active_page().page_id, previous);
    assert_eq!(terminal.workbench.pages.stack_positions().len(), 1);

    terminal.key("C-i");
    assert_eq!(terminal.active_page().page_id, commits);
    terminal.key("C-i");
    assert_eq!(terminal.active_page().page_id, files);
    terminal.key("C-i");
    publish_history(&mut terminal, &["file"], vec![preview()]);
    assert!(terminal.active_page().preview.unwrap().focused);
    terminal.key("3");
    terminal.key("C-o");
    assert_eq!(terminal.active_page().page_id, previous);
    terminal.key("C-i");
    terminal
        .workbench
        .apply_request(HostRequest::Close, &terminal.state)
        .unwrap();
    terminal.key("C-o");
    assert_eq!(terminal.active_page().page_id, previous);
}

#[test]
fn history_returns_to_the_sidebar_before_the_project_diff_or_commits_load() {
    let mut terminal = Terminal::document("source");
    terminal
        .workbench
        .open_git_sidebar(&terminal.state)
        .unwrap();
    let sidebar = terminal.active_view();
    assert!(terminal.workbench.git_sidebar_focused());
    open_history(&mut terminal);
    let target = terminal.active_view();
    assert_ne!(target, sidebar);
    let commits = terminal.active_page().page_id;
    terminal.native("jump-backward");
    assert_eq!(terminal.active_view(), sidebar);
    assert!(terminal.workbench.git_sidebar_focused());
    assert!(matches!(
        terminal.workbench.pane_surface(target),
        PaneSurface::ProjectDiff
    ));
    terminal.native("jump-forward");
    assert_eq!(terminal.active_view(), target);
    assert_eq!(terminal.active_page().page_id, commits);
}

fn commit_summary(commit: &str, rows: Vec<zess_ui::DisplayRow>) -> HostRequest {
    HostRequest::PreviewGroup {
        panes: vec![zess_plugin::PreviewPane::View {
            id: "commit-summary".into(),
            path: commit.into(),
            header: "Files changed".into(),
            loading: false,
            key_scope: Some("git-history-preview".into()),
            content: zess_plugin::PreviewContent::Items {
                rows,
                column_alignment: zess_ui::ColumnAlignment::None,
            },
        }],
        layout: zess_plugin::PreviewLayout::Rows,
        focus: false,
    }
}

fn commit_diff(commit: &str, focus: bool) -> HostRequest {
    let file = |path: &str, raw: &str| zess_git::FileDiff {
        target: zess_git::DiffTarget {
            path: path.into(),
            original_path: None,
        },
        raw: raw.into(),
        rendered: None,
    };
    HostRequest::PreviewGroup {
        panes: vec![zess_plugin::PreviewPane::View {
            id: "commit-diff".into(),
            path: commit.into(),
            header: String::new(),
            loading: false,
            key_scope: Some("git-commit-preview".into()),
            content: zess_plugin::PreviewContent::GitDiff {
                diff: zess_git::GitDiff {
                    source: zess_git::DiffSource::Commit {
                        commit: commit.into(),
                    },
                    commit_parent: Some("b".repeat(40)),
                    files: vec![
                        file("first", "@@ -1 +1 @@\n-old\n+new\n"),
                        file(
                            "second",
                            "@@ -7 +12 @@\n-old_name\n+new_name\n@@ -21,2 +26,2 @@\n-old_tail\n-old_end\n+new_tail\n+new_end\n",
                        ),
                    ],
                },
            },
        }],
        layout: zess_plugin::PreviewLayout::Rows,
        focus,
    }
}

#[test]
fn jumping_between_a_commit_diff_and_its_source_restores_both_positions() {
    let mut terminal = Terminal::document("source");
    terminal.state = workspace().1;
    terminal.width = 200;
    terminal.bindings(&[
        ("global", "normal", &["g", "space"], "diff.edit-source"),
        ("global", "normal", &["C-o"], "jump-backward"),
        ("global", "normal", &["C-i"], "jump-forward"),
    ]);
    let commit = "a".repeat(40);
    open_history(&mut terminal);
    publish_history(&mut terminal, &[&commit], vec![commit_diff(&commit, true)]);
    let subscription = terminal.workbench.pages.subscription().unwrap();
    let (column, row) = cell(&terminal.render(), "old_tail");
    for kind in [zess_ui::MouseKind::Press, zess_ui::MouseKind::Release] {
        terminal.mouse(kind, (column + 3, row));
    }
    terminal.key("g");
    terminal.key("space");
    let (event, input) = terminal.last_update(subscription);
    let ResourceEvent::CommitSource {
        commit: revision,
        path,
        line,
        fullscreen,
    } = event
    else {
        panic!("a historical diff should request the selected revision");
    };
    assert_eq!(revision, "b".repeat(40));
    assert_eq!(path, "second");
    assert_eq!(line, 20);

    terminal.state.buffers[1].kind = BufferKind::Snapshot {
        id: zess_plugin::SnapshotId {
            repository: "/project".into(),
            commit: revision,
            path,
            blob: "c".repeat(40),
        },
        title: None,
    };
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
                    line,
                    fullscreen,
                }),
                document_scoped: false,
                metadata: None,
                output: PluginOutput::default(),
            },
            &terminal.state,
        )
        .unwrap();
    let DocumentEvent::Snapshot(mut document) = snapshot(8) else {
        unreachable!()
    };
    document.text = format!("{}old_tail\nold_end", "line\n".repeat(20));
    document.readonly = true;
    terminal
        .workbench
        .apply_document(DocumentEvent::Snapshot(document), &terminal.state)
        .unwrap();
    assert_eq!(terminal.workbench.documents.position(8, 1), Some((20, 0)));

    terminal.key("C-o");
    publish_history(&mut terminal, &[&commit], vec![commit_diff(&commit, false)]);
    assert_eq!(buffers(&terminal.workbench, 1), [7]);
    assert_eq!(cell(&terminal.render(), "old_tail"), (column, row));
    let (text, view) = terminal.workbench.pages.preview_text().unwrap();
    assert_eq!(text.text(), "old_name\nold_tail\nold_end");
    assert_eq!(text.view(view).cursor(), (1, 3));
    terminal.key("C-i");
    assert_eq!(terminal.workbench.active_pane().unwrap().buffer_id, 8);
    assert_eq!(terminal.workbench.documents.position(8, 1), Some((20, 0)));
}

#[test]
fn jumping_back_from_a_commit_diff_returns_to_commits_before_older_text_jumps() {
    let mut terminal = Terminal::document("source\nsecond");
    terminal.native("goto-file-end");
    assert_eq!(terminal.workbench.documents.position(7, 1), Some((1, 0)));
    open_history(&mut terminal);
    publish_history(&mut terminal, &["one"], vec![]);
    terminal
        .workbench
        .pages
        .allow_preview_focus("git-history", "show-commit-diff");
    publish_history(&mut terminal, &["one"], vec![commit_diff("one", false)]);
    assert!(terminal.active_page().preview.unwrap().focused);
    terminal.native("jump-backward");
    assert_eq!(terminal.workbench.pages.scope(), Some("git-history"));
    terminal.native("jump-backward");
    assert!(
        terminal
            .workbench
            .active_document(&terminal.state)
            .is_some()
    );
    assert_eq!(terminal.workbench.documents.position(7, 1), Some((1, 0)));
    terminal.native("jump-backward");
    assert_eq!(terminal.workbench.documents.position(7, 1), Some((0, 0)));
}

#[test]
fn jumping_back_from_the_end_of_a_commit_diff_returns_to_the_first_file_before_the_list() {
    let mut terminal = Terminal::document("source");
    open_history(&mut terminal);
    publish_history(&mut terminal, &["one"], vec![commit_diff("one", true)]);
    for (command, path) in [
        ("goto-file-end", "second"),
        ("jump-backward", "first"),
        ("jump-forward", "second"),
        ("jump-backward", "first"),
    ] {
        terminal.native(command);
        assert_eq!(
            terminal
                .workbench
                .pages
                .file_references()
                .unwrap()
                .0
                .as_deref(),
            Some(path)
        );
    }
    terminal.native("jump-backward");
    assert_eq!(terminal.workbench.pages.scope(), Some("git-history"));
}

#[test]
fn jumping_forward_restores_the_files_changed_selection_by_file_id() {
    use zess_protocol::editor_events::EditorSelection;
    use zess_ui::MouseKind;

    let mut terminal = Terminal::document("source");
    terminal.state.editor_options.mouse = true;
    open_history(&mut terminal);
    let files = vec![item("first.rs"), item("second.rs")];
    publish_history(
        &mut terminal,
        &["one"],
        vec![commit_summary("one", files.clone())],
    );
    let second = cell(&terminal.render(), "second.rs");
    terminal.mouse(MouseKind::Press, second);
    terminal.mouse(MouseKind::Release, second);
    terminal.native("data.select-mode");
    terminal.native("data.move-up");
    let selection = Some(EditorSelection::Items {
        selection: zess_plugin::ItemSelection {
            primary: Some("first.rs".into()),
            anchor: Some("second.rs".into()),
            selected: vec!["first.rs".into(), "second.rs".into()],
        },
    });
    assert_eq!(terminal.workbench.pages.event_selection(), selection);
    terminal.native("jump-backward");
    assert_eq!(terminal.workbench.pages.scope(), Some("git-history"));
    terminal.native("jump-backward");
    terminal.native("jump-forward");
    let mut rows = vec![zess_ui::DisplayRow::default()];
    rows.extend(files);
    publish_history(&mut terminal, &["one"], vec![commit_summary("one", rows)]);
    terminal.native("jump-forward");
    assert_eq!(terminal.workbench.pages.mode(), Some(ModeId::SELECT));
    assert_eq!(terminal.workbench.pages.event_selection(), selection);
}

#[test]
fn a_failed_file_list_ends_the_pending_commit_diff_jump() {
    let mut terminal = Terminal::document("source");
    open_history(&mut terminal);
    publish_history(&mut terminal, &["one"], vec![commit_diff("one", true)]);
    terminal.native("jump-backward");
    terminal.native("jump-backward");
    terminal.native("jump-forward");
    let summary = commit_summary("one", vec![item("first"), item("second")]);
    publish_history(&mut terminal, &["one"], vec![summary]);
    terminal.native("jump-forward");
    let error = zess_ui::DisplayRow {
        text: "failed to load files".into(),
        style: "error".into(),
        ..Default::default()
    };
    publish_history(
        &mut terminal,
        &["one"],
        vec![commit_summary("one", vec![error])],
    );
    publish_history(&mut terminal, &["one"], vec![commit_diff("one", false)]);
    assert_eq!(terminal.workbench.pages.scope(), Some("git-history"));
}

#[test]
fn jumping_forward_waits_for_the_requested_commit_and_restores_the_old_file_selection() {
    use zess_plugin::review::{ReviewQuote, ReviewSource};
    use zess_ui::MouseKind;

    let commit = "a".repeat(40);
    let mut terminal = Terminal::document("source");
    terminal.width = 200;
    terminal.state.editor_options.mouse = true;
    terminal.bindings(&[
        ("global", "normal", &["C-o"], "jump-backward"),
        ("global", "normal", &["C-i"], "jump-forward"),
    ]);
    open_history(&mut terminal);
    publish_history(&mut terminal, &[&commit], vec![commit_diff(&commit, true)]);
    let frame = terminal.render();
    let (column, row) = cell(&frame, "old_tail");
    terminal.mouse(MouseKind::Press, cell(&frame, "old_end"));
    terminal.mouse(MouseKind::Drag, (column + 3, row));
    terminal.mouse(MouseKind::Release, (column + 3, row));
    let quote = ReviewQuote {
        source: ReviewSource::Commit {
            path: "second".into(),
            commit: "b".repeat(40),
        },
        start_line: 21,
        end_line: 22,
        code: "old_tail\nold_end\n".into(),
    };
    assert_eq!(
        terminal.workbench.selected_lines(&terminal.state).unwrap(),
        quote
    );
    let (buffer, view) = terminal.workbench.pages.preview_text().unwrap();
    assert_eq!(buffer.view(view).cursor(), (1, 3));
    terminal.key("C-o");
    terminal.key("C-o");
    assert!(
        terminal
            .workbench
            .active_document(&terminal.state)
            .is_some()
    );

    terminal.key("C-i");
    let summary = commit_summary(&commit, vec![item("first"), item("second")]);
    publish_history(&mut terminal, &[&commit], vec![summary.clone()]);
    let subscription = terminal.workbench.pages.subscription().unwrap();
    let effects = terminal.key("C-i");
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Command(CommandAction::Request {
            target: CommandTarget::Page { subscription_id, input },
            request: HostRequest::BufferEvent { kind, event, .. },
        }) if *subscription_id == subscription && input.selection.primary.as_ref() == Some(&commit)
            && kind == "git-history" && event == "show-commit-diff"
    )));
    for late in [
        summary,
        commit_summary("other", vec![zess_ui::DisplayRow::default()]),
        commit_diff("other", true),
    ] {
        publish_history(&mut terminal, &[&commit], vec![late]);
        assert_eq!(terminal.workbench.pages.scope(), Some("git-history"));
    }

    publish_history(&mut terminal, &[&commit], vec![commit_diff(&commit, false)]);
    let (buffer, view) = terminal.workbench.pages.preview_text().unwrap();
    assert_eq!(buffer.text(), "old_name\nold_tail\nold_end");
    assert_eq!(buffer.view(view).cursor(), (1, 3));
    assert_eq!(
        terminal.workbench.selected_lines(&terminal.state).unwrap(),
        quote
    );
    terminal.key("C-o");
    assert_eq!(terminal.workbench.pages.scope(), Some("git-history"));
    terminal.key("C-o");
    assert!(
        terminal
            .workbench
            .active_document(&terminal.state)
            .is_some()
    );
}
