use super::*;
use crate::workbench::tests::fixtures::{Terminal, item};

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

#[test]
fn jumping_back_folds_a_temporary_document_only_when_leaving_it() {
    let (mut w, state) = workspace();
    w.definition_found(7, 1, 8, 2, 1, &state).unwrap();
    w.apply_document(snapshot(8), &state).unwrap();
    w.definition_found(8, 1, 8, 6, 1, &state).unwrap();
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
        w.document_location_opened(w.active_pane().unwrap(), id, None, 1, &state)
            .unwrap();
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
    w.definition_found(7, 1, 7, 6, 1, &state).unwrap();
    native(&mut w, &state, "jump-backward");
    w.definition_found(7, 1, 8, 3, 1, &state).unwrap();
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
    w.definition_found(7, 1, 7, 4, 1, &state).unwrap();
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
    w.definition_found(7, 1, 7, 0, 1, &state).unwrap();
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

fn open_search_pages(terminal: &mut Terminal) -> u64 {
    use zess_plugin::{PluginOutput, SearchMatch, SearchPage, SearchPageUpdate};
    terminal
        .workbench
        .pages
        .open("workspace-search", json!({"pattern":"needle"}));
    let subscription = terminal.workbench.pages.subscription().unwrap();
    let second = zess_plugin::SearchCursor {
        path: "gamma".into(),
        line: 0,
    };
    let publish = |terminal: &mut Terminal, generation, start, next, paths: &[&str]| {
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
                        workspace_search: Some(SearchPageUpdate::Ready(SearchPage {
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
                        })),
                        ..Default::default()
                    },
                },
                &terminal.state,
            )
            .unwrap();
    };
    publish(terminal, 0, None, Some(second.clone()), &["alpha", "beta"]);
    terminal.native("workspace-search.next-page");
    let generation = terminal.last_update(subscription).1.generation;
    publish(terminal, generation, Some(second), None, &["gamma"]);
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
            Some("removed:0".into()),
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
fn list_jumps_restore_the_requested_item_and_keep_only_explicit_file_visits() {
    for search in [false, true] {
        let mut terminal = Terminal::document("source");
        let (_, state) = workspace();
        terminal.state = state;
        let (subscription, requested) = if search {
            let subscription = open_search_pages(&mut terminal);
            (subscription, "alpha:0")
        } else {
            (
                terminal.open_files(vec![item("alpha"), item("beta")], vec![]),
                "alpha",
            )
        };
        let page = terminal.workbench.pages.active_page_id().unwrap();
        assert_eq!(terminal.workbench.pages.primary_item(), Some(requested));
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
                Some(requested.to_owned()),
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
        assert_eq!(terminal.workbench.pages.primary_item(), Some(requested));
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
fn folding_and_reopening_a_jump_preserves_layout_redo() {
    let (mut w, state) = workspace();
    w.split_pane(Axis::Vertical, &state).unwrap();
    native(&mut w, &state, "stack.undo");
    w.definition_found(7, 1, 8, 2, 1, &state).unwrap();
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
    assert!(matches!(
        effects.as_slice(),
        [Effect::OpenFileReferences { references, .. },
         Effect::Command(CommandAction::GotoDefinition { buffer_id: 7, .. })]
        if references == &["abcdefghi"]
    ));
    effects.clear();

    w.document_location_opened(source, 8, Some(2), 1, &state)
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
    w.document_location_opened(source, 8, Some(3), 1, &state)
        .unwrap();
    w.page_document_closed(source.buffer_id);
    assert_eq!(w.active_pane(), Some(source));
    assert_eq!(buffers(&w, 1), [7]);
}

#[test]
fn undoing_a_close_keeps_the_jump_layer_until_redo_closes_it() {
    let (mut w, state) = workspace();
    w.definition_found(7, 1, 8, 2, 1, &state).unwrap();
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
