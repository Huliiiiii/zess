use zess_plugin::{CommandImplementation, CommandScope, PluginRegistrar, Registry};
use zess_protocol::{
    BufferSummary, ClientWorkspace, document::DocumentSnapshot, workspace_view::LayerContent,
};

use super::*;

mod manager;

fn snapshot(buffer_id: u64) -> DocumentEvent {
    DocumentEvent::Snapshot(DocumentSnapshot {
        buffer_id,
        version: 1,
        text: "abcdefghi".into(),
        path: Some(format!("/project/{buffer_id}.rs")),
        language: None,
        modified: false,
        readonly: false,
        history: zess_protocol::document::DocumentHistory::default(),
    })
}

fn documents(buffers: &[u64]) -> (Workbench, SessionSnapshot) {
    let state = SessionSnapshot {
        workspace: ClientWorkspace {
            current: Some(buffers[0]),
            buffers: buffers.to_vec(),
        },
        buffers: buffers
            .iter()
            .map(|&id| BufferSummary {
                id,
                kind: BufferKind::Text {
                    path: Some(format!("/project/{id}.rs")),
                },
                modified: false,
                deleted: false,
                definition_supported: false,
                diagnostics: None,
            })
            .collect(),
        editor_options: zess_plugin::EditorOptions {
            mouse: true,
            scroll_lines: 2,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, buffers[0])),
        ..Default::default()
    };
    workbench.synchronize(&state);
    for (index, &buffer_id) in buffers.iter().enumerate() {
        if index > 0 {
            workbench.document_opened(1, buffer_id, &state);
        }
        workbench
            .apply_document(snapshot(buffer_id), &state)
            .unwrap();
    }
    (workbench, state)
}

fn native(workbench: &mut Workbench, state: &SessionSnapshot, name: &str) {
    workbench
        .native(name, Value::Null, state, &mut Vec::new())
        .unwrap();
}

fn ids(workbench: &Workbench, pane: u64) -> Vec<u64> {
    workbench.stack.layers[&pane]
        .iter()
        .map(|layer| layer.id)
        .collect()
}

fn buffers(workbench: &Workbench, pane: u64) -> Vec<u64> {
    workbench.stack.layers[&pane]
        .iter()
        .filter_map(|layer| match &layer.content {
            LayerContent::Document { buffer_id, .. } => Some(*buffer_id),
            _ => None,
        })
        .collect()
}

#[test]
fn moving_a_reverse_selection_preserves_layer_order_and_undo_restores_the_stack() {
    let (mut workbench, state) = documents(&[7, 8, 9, 10]);
    native(&mut workbench, &state, "stack.open-manager");
    let original = ids(&workbench, 1);
    let [a, b, c, d, manager] = original[..] else {
        panic!("four visits and the manager")
    };

    native(&mut workbench, &state, "data.goto-last");
    native(&mut workbench, &state, "data.select-mode");
    native(&mut workbench, &state, "data.move-up");
    workbench
        .native(
            "stack.move-to",
            json!({"argument": "2"}),
            &state,
            &mut Vec::new(),
        )
        .unwrap();
    assert_eq!(ids(&workbench, 1), [c, d, a, b, manager]);

    native(&mut workbench, &state, "undo");
    assert_eq!(ids(&workbench, 1), original);
}

#[test]
fn pasting_a_selection_inserts_fresh_layers_once_and_undo_preserves_the_originals() {
    let (mut workbench, state) = documents(&[7, 8, 9]);
    native(&mut workbench, &state, "stack.open-manager");
    let original = ids(&workbench, 1);
    native(&mut workbench, &state, "data.move-down");
    native(&mut workbench, &state, "data.extend-lines");
    native(&mut workbench, &state, "yank");
    native(&mut workbench, &state, "data.goto-last");
    native(&mut workbench, &state, "paste-before");

    assert_eq!(buffers(&workbench, 1), [7, 8, 9, 8, 9]);
    let rows = workbench.stack_rows(1, &state).unwrap().collect::<Vec<_>>();
    assert_eq!(rows[1].title, "9.rs");
    assert_eq!(rows[3].title, "9.rs");
    let pasted = ids(&workbench, 1);
    assert_eq!(&pasted[3..], &original[1..]);
    assert_ne!(pasted[1], pasted[2]);
    assert!(!original.contains(&pasted[1]));
    assert!(!original.contains(&pasted[2]));

    native(&mut workbench, &state, "undo");
    assert_eq!(ids(&workbench, 1), original);
    native(&mut workbench, &state, "stack.redo");
    assert_eq!(ids(&workbench, 1), pasted);
}

#[test]
fn jumping_to_a_visible_label_selects_the_corresponding_layer_after_scrolling() {
    let (mut workbench, state) = documents(&[7, 8, 9, 10, 11]);
    let mut registry = Registry::<()>::default();
    registry.register_action(
        "data.goto-word",
        "Jump to item",
        CommandScope::focused(&["data"]),
        CommandImplementation::Native,
    );
    registry.binding("data", "normal", &["g", "w"], "data.goto-word");
    workbench.set_catalog(registry.binding_catalog());
    native(&mut workbench, &state, "stack.open-manager");
    workbench.render(&state, 32, 5).unwrap();
    workbench
        .mouse(
            &MouseEvent {
                kind: MouseKind::ScrollDown,
                column: 4,
                row: 0,
            },
            &state,
            32,
            5,
        )
        .unwrap();

    for key in ["g", "w"] {
        workbench.key(key, &state, 32).unwrap();
    }
    let frame = workbench.render(&state, 32, 5).unwrap();
    let labels = frame
        .rows
        .iter()
        .flat_map(|row| &row.spans)
        .filter(|span| span.style == zess_ui::JUMP_LABEL_STYLE)
        .map(|span| span.text.as_str())
        .collect::<Vec<_>>();
    assert_eq!(labels, ["aa", "ab", "ac"]);
    for key in ["a", "b"] {
        workbench.key(key, &state, 32).unwrap();
    }
    native(&mut workbench, &state, "delete-without-yank");
    assert_eq!(buffers(&workbench, 1), [7, 8, 10, 11]);
}

#[test]
fn range_bindings_exclude_the_current_row_and_an_empty_delete_keeps_the_register() {
    let (mut workbench, state) = documents(&[7, 8, 9, 10]);
    let mut registry = Registry::<()>::default();
    for (key, name) in [("2", "data.count-2"), ("j", "data.move-down")] {
        registry.register_action(
            name,
            name,
            CommandScope::focused(&["data"]),
            CommandImplementation::Native,
        );
        registry.binding("data", "normal", &[key], name);
    }
    registry.register_action(
        "delete",
        "Delete",
        CommandScope::focused(&["stack-manager"]),
        CommandImplementation::Native,
    );
    for (key, range) in [("a", "before-selection"), ("b", "after-selection")] {
        registry.keymap.map_with_argument(
            "stack-manager",
            "normal",
            vec!["d".into(), key.into()],
            Some("delete".into()),
            Some(range.into()),
        );
    }
    workbench.set_catalog(registry.binding_catalog());
    native(&mut workbench, &state, "stack.open-manager");

    for key in ["2", "j", "d", "b"] {
        workbench.key(key, &state, 80).unwrap();
    }
    assert_eq!(buffers(&workbench, 1), [9, 10]);

    for key in ["d", "b"] {
        workbench.key(key, &state, 80).unwrap();
    }
    native(&mut workbench, &state, "paste-after");
    assert_eq!(buffers(&workbench, 1), [7, 8, 9, 10]);

    native(&mut workbench, &state, "undo");
    for key in ["d", "a"] {
        workbench.key(key, &state, 80).unwrap();
    }
    assert_eq!(buffers(&workbench, 1), [9]);
    assert_eq!(workbench.active_document(&state).unwrap().buffer_id, 9);
}

#[test]
fn moving_the_last_layer_back_closes_its_pane_and_focus_follows_the_layer() {
    let (mut workbench, state) = documents(&[7, 8]);
    native(&mut workbench, &state, "stack.open-manager");
    let original = ids(&workbench, 1);
    native(&mut workbench, &state, "data.move-down");
    native(&mut workbench, &state, "stack.split-right");
    workbench.render(&state, 80, 24).unwrap();

    let panes = workbench.panes.as_ref().unwrap().panes();
    let right = panes[1].view_id;
    assert_eq!(ids(&workbench, 1), [original[0], original[2]]);
    assert_eq!(ids(&workbench, right), [original[1]]);

    workbench.focus_pane(right);
    native(&mut workbench, &state, "stack.move-left");
    assert_eq!(workbench.panes.as_ref().unwrap().panes().len(), 1);
    assert_eq!(
        workbench.active_document(&state),
        Some(DocumentPane {
            view_id: 1,
            buffer_id: 8
        })
    );
    assert_eq!(ids(&workbench, 1), [original[0], original[2], original[1]]);

    native(&mut workbench, &state, "stack.open-manager");
    let later = workbench.stack_top(1).unwrap();
    native(&mut workbench, &state, "undo");
    assert_eq!(
        workbench
            .panes
            .as_ref()
            .unwrap()
            .panes()
            .iter()
            .map(|pane| pane.view_id)
            .collect::<Vec<_>>(),
        [1, right]
    );
    assert_eq!(workbench.active_pane().unwrap().view_id, right);
    assert_eq!(ids(&workbench, 1), [original[0], original[2], later]);
    assert_eq!(ids(&workbench, right), [original[1]]);
}

#[test]
fn a_blocked_delete_preserves_the_selection_and_the_previous_yank() {
    let (mut workbench, state) = documents(&[7, 8]);
    workbench
        .documents
        .edit(8, 1, |text| text.execute(1, TextCommand::Delete))
        .unwrap();
    native(&mut workbench, &state, "stack.open-manager");
    let frame = workbench.render(&state, 32, 8).unwrap();
    assert_eq!(frame.rows[1].spans[1].text.trim_end(), "8.rs *");

    native(&mut workbench, &state, "data.goto-last");
    native(&mut workbench, &state, "yank");
    native(&mut workbench, &state, "data.move-up");
    let original = workbench.workspace_view(&state);
    assert!(
        workbench
            .native("delete", Value::Null, &state, &mut Vec::new())
            .is_err()
    );
    assert_eq!(workbench.workspace_view(&state).stacks, original.stacks);

    native(&mut workbench, &state, "paste-before");
    assert_eq!(buffers(&workbench, 1), [7, 8, 7]);
}

#[test]
fn undoing_a_close_after_reopening_a_cached_page_restores_an_independent_view() {
    let (mut workbench, state) = documents(&[7]);
    workbench.pages.open("files", Value::Null);
    workbench.sync_stack_pages().unwrap();
    let original = workbench.stack_top(1).unwrap();
    native(&mut workbench, &state, "quit");
    workbench.pages.open("files", Value::Null);
    workbench.sync_stack_pages().unwrap();
    let reopened = workbench.stack_top(1).unwrap();

    native(&mut workbench, &state, "stack.open-manager");
    let manager = workbench.stack_top(1).unwrap();
    native(&mut workbench, &state, "undo");
    assert_eq!(&ids(&workbench, 1)[1..], &[original, reopened, manager]);
    let pages = workbench.pages.stack_positions();
    assert_ne!(pages[0].page_id, pages[1].page_id);
    assert_eq!(pages[0].model_id(), pages[1].model_id());
}

#[test]
fn returning_from_a_second_visit_to_the_same_document_restores_the_first_cursor() {
    let (mut workbench, state) = documents(&[7]);
    let pane = workbench.active_document(&state).unwrap();
    workbench
        .documents
        .edit(7, pane.view_id, |text| {
            text.select_at(pane.view_id, 2, false);
            Ok(TextEffect::default())
        })
        .unwrap();
    workbench
        .document_location_opened(pane, 7, Some(6), 1, &state)
        .unwrap();
    assert_eq!(workbench.documents.position(7, pane.view_id), Some((0, 6)));
    assert_eq!(buffers(&workbench, 1), [7, 7]);

    native(&mut workbench, &state, "quit");
    assert_eq!(workbench.documents.position(7, pane.view_id), Some((0, 2)));
    assert_eq!(buffers(&workbench, 1), [7]);
}

#[test]
fn edits_after_reconnect_move_the_cursor_of_a_covered_visit_to_the_same_document() {
    let (mut workbench, state) = documents(&[7]);
    let pane = workbench.active_document(&state).unwrap();
    workbench
        .documents
        .edit(7, pane.view_id, |text| {
            text.select_at(pane.view_id, 6, false);
            Ok(TextEffect::default())
        })
        .unwrap();
    workbench
        .document_location_opened(pane, 7, Some(2), 1, &state)
        .unwrap();
    let saved = workbench.workspace_view(&state);

    let mut restored = Workbench::default();
    restored.restore(&saved, &state).unwrap();
    restored.apply_document(snapshot(7), &state).unwrap();
    assert_eq!(restored.documents.position(7, pane.view_id), Some((0, 2)));
    restored.paste("xy", &state).unwrap();
    native(&mut restored, &state, "quit");
    assert_eq!(restored.documents.position(7, pane.view_id), Some((0, 8)));
}

#[test]
fn scrolling_the_manager_keeps_absolute_numbers_and_clicks_select_the_displayed_layer() {
    let (mut workbench, state) = documents(&[7, 8, 9, 10, 11]);
    native(&mut workbench, &state, "stack.open-manager");
    let frame = workbench.render(&state, 32, 5).unwrap();
    assert_eq!(frame.rows[0].spans[1].text.trim_end(), "Stack Manager");
    assert_eq!(frame.cursor, Some((3, 0)));

    let mut mouse = MouseEvent {
        kind: MouseKind::ScrollDown,
        column: 4,
        row: 0,
    };
    workbench.mouse(&mouse, &state, 32, 5).unwrap();
    let frame = workbench.render(&state, 32, 5).unwrap();
    assert_eq!(frame.rows[0].spans[0].text, "3  ");
    assert_eq!(frame.rows[0].spans[1].text.trim_end(), "10.rs");

    mouse.kind = MouseKind::Press;
    workbench.mouse(&mouse, &state, 32, 5).unwrap();
    native(&mut workbench, &state, "delete-without-yank");
    assert_eq!(buffers(&workbench, 1), [7, 8, 9, 11]);
}

#[test]
fn restoring_a_stack_skips_discarded_scratch_documents_without_reusing_layer_ids() {
    let (mut workbench, mut state) = documents(&[7, 8, 9]);
    state.buffers[1].kind = BufferKind::Text { path: None };
    let last_id = workbench.stack_top(1).unwrap();
    native(&mut workbench, &state, "quit");
    let saved = workbench.workspace_view(&state);

    state.buffers.retain(|buffer| buffer.id != 8);
    state.workspace.buffers.retain(|&id| id != 8);
    let mut restored = Workbench::default();
    restored.restore(&saved, &state).unwrap();
    assert_eq!(buffers(&restored, 1), [7]);
    assert_eq!(restored.active_pane().unwrap().buffer_id, 7);
    assert!(!restored.documents.is_waiting_for_document(8));

    restored.document_opened(1, 9, &state);
    assert!(restored.stack_top(1).unwrap() > last_id);
}

#[test]
fn restoring_a_manager_keeps_the_covered_documents_and_its_selection() {
    let (mut workbench, state) = documents(&[7, 8, 9]);
    native(&mut workbench, &state, "stack.open-manager");
    native(&mut workbench, &state, "data.move-down");
    native(&mut workbench, &state, "data.extend-lines");
    let saved = workbench.workspace_view(&state);
    assert_eq!(saved.stack_documents().collect::<Vec<_>>(), [7, 8, 9]);

    let mut restored = Workbench::default();
    restored.restore(&saved, &state).unwrap();
    assert_eq!(ids(&restored, 1), ids(&workbench, 1));
    assert!(restored.documents.is_waiting_for_document(7));
    assert!(restored.documents.is_waiting_for_document(8));
    native(&mut restored, &state, "delete-without-yank");
    assert_eq!(buffers(&restored, 1), [7]);
}

#[test]
fn a_separate_manager_keeps_its_target_when_the_last_layer_is_deleted_and_restored() {
    let (mut workbench, state) = documents(&[7, 8]);
    let mut catalog = BindingCatalog::default();
    catalog
        .status
        .view_options
        .insert("stack-manager".into(), json!({"placement":"left"}));
    workbench.set_catalog(catalog);
    native(&mut workbench, &state, "stack.open-manager");
    let host = workbench.active_pane().unwrap().view_id;
    assert_ne!(host, 1);
    let original = ids(&workbench, 1);
    assert_eq!(workbench.panes.as_ref().unwrap().panes()[0].view_id, host);
    native(&mut workbench, &state, "data.select-all");
    native(&mut workbench, &state, "delete");
    assert_eq!(workbench.active_manager().unwrap().position.target, 1);
    assert!(workbench.stack_rows(1, &state).is_none());
    assert_eq!(workbench.panes.as_ref().unwrap().panes().len(), 1);
    native(&mut workbench, &state, "undo");
    assert_eq!(ids(&workbench, 1), original);
    assert_eq!(workbench.active_pane().unwrap().view_id, host);
    assert_eq!(workbench.active_manager().unwrap().position.target, 1);
}

#[test]
fn undoing_a_paste_keeps_the_manager_opened_after_it_and_skips_an_unchanged_move() {
    let (mut workbench, state) = documents(&[7]);
    native(&mut workbench, &state, "stack.open-manager");
    let original = ids(&workbench, 1);
    native(&mut workbench, &state, "yank");
    native(&mut workbench, &state, "paste-after");
    native(&mut workbench, &state, "stack.open-manager");
    let latest = workbench.stack_top(1).unwrap();
    assert_eq!(ids(&workbench, 1).len(), 4);
    workbench
        .native(
            "stack.move-to",
            json!({"argument": "1"}),
            &state,
            &mut Vec::new(),
        )
        .unwrap();
    native(&mut workbench, &state, "undo");
    assert_eq!(ids(&workbench, 1), [original[0], original[1], latest]);
}

#[test]
fn undoing_a_split_restores_the_moved_view_and_keeps_later_visits_in_the_new_pane() {
    let (mut workbench, state) = documents(&[7, 8]);
    let original = ids(&workbench, 1);
    native(&mut workbench, &state, "stack.split-right");
    let right = workbench.active_pane().unwrap().view_id;
    workbench
        .documents
        .edit(8, right, |text| {
            text.select_at(right, 5, false);
            Ok(TextEffect::default())
        })
        .unwrap();
    workbench.document_opened(right, 7, &state);
    native(&mut workbench, &state, "stack.open-manager");
    let later = ids(&workbench, right);

    native(&mut workbench, &state, "undo");
    assert_eq!(ids(&workbench, right), &later[1..]);
    assert_eq!(ids(&workbench, 1), original);
    assert_eq!(workbench.active_pane().unwrap().view_id, 1);
    assert_eq!(workbench.documents.position(8, 1), Some((0, 5)));
}

#[test]
fn undoing_a_move_restores_noncontiguous_layers_to_their_original_positions() {
    let (mut workbench, state) = documents(&[7, 8, 9, 10]);
    native(&mut workbench, &state, "stack.open-manager");
    let original = ids(&workbench, 1);
    workbench
        .stack
        .manager_rows(1)
        .unwrap()
        .0
        .select(&[original[2], original[0]]);
    workbench
        .native(
            "stack.move-to",
            json!({"argument": "2"}),
            &state,
            &mut Vec::new(),
        )
        .unwrap();
    assert_eq!(buffers(&workbench, 1), [8, 10, 7, 9]);
    native(&mut workbench, &state, "undo");
    assert_eq!(ids(&workbench, 1), original);
    native(&mut workbench, &state, "redo");
    assert_eq!(buffers(&workbench, 1), [8, 10, 7, 9]);
}

#[test]
fn undoing_a_paste_can_be_retried_when_the_dirty_document_has_another_view() {
    let (mut workbench, state) = documents(&[7]);
    native(&mut workbench, &state, "stack.open-manager");
    native(&mut workbench, &state, "data.goto-last");
    native(&mut workbench, &state, "delete");
    native(&mut workbench, &state, "paste-before");
    workbench
        .documents
        .edit(7, 1, |text| text.execute(1, TextCommand::Delete))
        .unwrap();
    native(&mut workbench, &state, "stack.open-manager");
    let before = ids(&workbench, 1);
    assert!(
        workbench
            .native("undo", Value::Null, &state, &mut Vec::new())
            .is_err()
    );
    assert_eq!(ids(&workbench, 1), before);

    workbench.document_opened(1, 7, &state);
    let visit = workbench.stack_top(1).unwrap();
    native(&mut workbench, &state, "stack.open-manager");
    let manager = workbench.stack_top(1).unwrap();
    native(&mut workbench, &state, "undo");
    assert_eq!(ids(&workbench, 1), [before[0], before[2], visit, manager]);
}

#[test]
fn a_refused_exit_keeps_the_previous_yank_when_deleting_the_entire_stack() {
    let (mut workbench, mut state) = documents(&[7, 8]);
    native(&mut workbench, &state, "stack.open-manager");
    native(&mut workbench, &state, "data.goto-last");
    native(&mut workbench, &state, "yank");
    native(&mut workbench, &state, "data.select-all");
    let original = ids(&workbench, 1);
    state.buffers.push(BufferSummary {
        id: 9,
        kind: BufferKind::Text { path: None },
        modified: true,
        deleted: false,
        definition_supported: false,
        diagnostics: None,
    });

    let mut effects = Vec::new();
    workbench
        .native("delete", Value::Null, &state, &mut effects)
        .unwrap();
    assert!(matches!(effects.as_slice(), [Effect::Notice(_)]));
    assert_eq!(ids(&workbench, 1), original);
    native(&mut workbench, &state, "paste-after");
    assert_eq!(buffers(&workbench, 1), [7, 7, 8]);
}

fn switch_to_git_history(workbench: &mut Workbench) {
    let request = HostRequest::Navigate {
        navigation: Navigation::Page {
            group: "git".into(),
            current: "changes".into(),
            page: "history".into(),
            kind: "git-history".into(),
            argument: json!({}),
            source: Some(zess_plugin::PageNavigationSource {
                kind: "git".into(),
                tab_kind: "git".into(),
            }),
        },
    };
    assert!(workbench.pages.request(&request, 1));
    workbench.sync_stack_pages().unwrap();
    assert_eq!(workbench.pages.scope(), Some("git-history"));
}

fn git_page_with_dirty_preview() -> (Workbench, SessionSnapshot, DocumentPane) {
    let (mut workbench, state) = documents(&[7, 8]);
    native(&mut workbench, &state, "quit");
    workbench.pages.open("git", json!({}));
    workbench.sync_stack_pages().unwrap();
    let mut pages = workbench.pages.snapshot();
    pages.stack[0].selection = zess_plugin::ItemSelection {
        primary: Some("file:8.rs".into()),
        anchor: Some("file:8.rs".into()),
        selected: vec!["file:8.rs".into()],
    };
    workbench.pages.restore(pages);
    let baseline = zess_git::IndexSnapshot {
        index: serde_json::from_value(json!({
            "index": "/project/.git/index",
            "path": "8.rs",
            "entry": null,
        }))
        .unwrap(),
        text: String::new(),
    };
    let (preview, _) = workbench.pages.bind_live_diff(8, baseline, None).unwrap();
    workbench
        .documents
        .execute(8, preview.view_id, TextCommand::Delete)
        .unwrap();
    (workbench, state, preview)
}

#[test]
fn a_cached_git_preview_survives_quit_but_manager_deletion_requires_another_dirty_view() {
    let (mut workbench, state, preview) = git_page_with_dirty_preview();
    native(&mut workbench, &state, "quit");
    workbench.pages.open("git", json!({}));
    workbench.sync_stack_pages().unwrap();
    let git = workbench.stack_top(1).unwrap();
    native(&mut workbench, &state, "stack.open-manager");
    native(&mut workbench, &state, "data.move-down");
    let before = ids(&workbench, 1);
    assert!(
        workbench
            .native("delete", Value::Null, &state, &mut Vec::new())
            .is_err()
    );
    assert_eq!(ids(&workbench, 1), before);
    assert!(workbench.documents.view_state(8, preview.view_id).is_some());

    workbench.document_opened(1, 8, &state);
    native(&mut workbench, &state, "stack.open-manager");
    workbench.stack.manager_rows(1).unwrap().0.select(&[git]);
    native(&mut workbench, &state, "delete");
    assert!(workbench.stack_layer_view(git).is_none());
    assert!(workbench.documents.view_state(8, preview.view_id).is_none());
    assert_eq!(workbench.documents.modified(8), Some(true));
}

#[test]
fn moving_the_last_layer_checks_the_inactive_preview_before_splitting_or_collapsing() {
    let (mut workbench, state, preview) = git_page_with_dirty_preview();
    native(&mut workbench, &state, "stack.split-right");
    switch_to_git_history(&mut workbench);
    workbench.render(&state, 80, 24).unwrap();
    let before = workbench.workspace_view(&state);
    for command in ["stack.move-left", "stack.split-right"] {
        assert!(
            workbench
                .native(command, Value::Null, &state, &mut Vec::new())
                .is_err()
        );
        assert_eq!(workbench.workspace_view(&state), before);
        assert!(workbench.documents.view_state(8, preview.view_id).is_some());
    }

    workbench.document_opened(1, 8, &state);
    native(&mut workbench, &state, "stack.move-left");
    assert_eq!(workbench.panes.as_ref().unwrap().panes().len(), 1);
    assert_eq!(workbench.pages.scope(), Some("git-history"));
    assert!(workbench.documents.view_state(8, preview.view_id).is_none());
    assert_eq!(workbench.documents.modified(8), Some(true));
}

#[test]
fn replay_uses_the_nearest_surviving_layer_below_a_replaced_git_tab() {
    for replay in ["stack.undo", "stack.redo"] {
        let (mut workbench, state) = documents(&[7, 8]);
        native(&mut workbench, &state, "quit");
        let bottom = workbench.stack_top(1).unwrap();
        workbench.pages.open("git", json!({}));
        workbench.sync_stack_pages().unwrap();
        workbench.document_opened(1, 8, &state);
        let moved = workbench.stack_top(1).unwrap();
        native(&mut workbench, &state, "stack.split-right");
        if replay == "stack.redo" {
            workbench.render(&state, 80, 24).unwrap();
            native(&mut workbench, &state, "stack.move-left");
            native(&mut workbench, &state, "stack.undo");
        }
        workbench.focus_pane(1);
        switch_to_git_history(&mut workbench);
        let history = workbench.stack_top(1).unwrap();
        native(&mut workbench, &state, replay);
        assert_eq!(ids(&workbench, 1), [bottom, moved, history]);
    }
}

#[test]
fn redo_reopens_the_destination_when_navigation_closed_it_after_undo() {
    let (mut workbench, state) = documents(&[7, 8]);
    let original = ids(&workbench, 1);
    native(&mut workbench, &state, "stack.split-right");
    let right = workbench.active_pane().unwrap().view_id;
    workbench
        .pages
        .open("workspace-search", json!({"pattern": "abc"}));
    workbench.sync_stack_pages().unwrap();

    native(&mut workbench, &state, "stack.undo");
    assert_eq!(ids(&workbench, 1), original);
    workbench.focus_pane(right);
    assert!(workbench.pages.close(false));
    workbench.sync_stack_pages().unwrap();
    assert_eq!(workbench.panes.as_ref().unwrap().panes().len(), 1);

    native(&mut workbench, &state, "stack.redo");
    assert_eq!(workbench.active_pane().unwrap().view_id, right);
    assert_eq!(ids(&workbench, right), [original[1]]);
    assert_eq!(ids(&workbench, 1), [original[0]]);
}

#[test]
fn redo_keeps_a_dirty_document_until_another_view_can_retain_it() {
    let (mut workbench, state) = documents(&[7, 8]);
    native(&mut workbench, &state, "stack.split-right");
    let right = workbench.active_pane().unwrap().view_id;
    native(&mut workbench, &state, "pane-close");
    native(&mut workbench, &state, "stack.undo");
    workbench
        .documents
        .edit(8, right, |text| text.execute(right, TextCommand::Delete))
        .unwrap();
    let original = ids(&workbench, right);
    assert!(
        workbench
            .native("stack.redo", Value::Null, &state, &mut Vec::new())
            .is_err()
    );
    assert_eq!(ids(&workbench, right), original);

    workbench.document_opened(1, 8, &state);
    native(&mut workbench, &state, "stack.redo");
    assert_eq!(workbench.panes.as_ref().unwrap().panes().len(), 1);
    assert_eq!(buffers(&workbench, 1), [7, 8]);
    assert_eq!(workbench.documents.modified(8), Some(true));
}

#[test]
fn redo_of_pane_only_keeps_new_layers_and_a_new_split_clears_redo() {
    let (mut workbench, state) = documents(&[7]);
    workbench.split_pane(Axis::Vertical, &state).unwrap();
    let middle = workbench.active_pane().unwrap().view_id;
    workbench.split_pane(Axis::Horizontal, &state).unwrap();
    let keep = workbench.active_pane().unwrap().view_id;
    let original = workbench.panes.as_ref().unwrap().panes();
    native(&mut workbench, &state, "pane-only");
    native(&mut workbench, &state, "stack.undo");
    assert_eq!(workbench.panes.as_ref().unwrap().panes(), original);

    workbench.focus_pane(middle);
    native(&mut workbench, &state, "stack.open-manager");
    let manager = workbench.stack_top(middle).unwrap();
    native(&mut workbench, &state, "redo");
    assert_eq!(ids(&workbench, middle), [manager]);
    assert_eq!(buffers(&workbench, keep), [7]);
    assert!(workbench.panes.as_ref().unwrap().get(1).is_none());

    native(&mut workbench, &state, "stack.undo");
    assert_eq!(workbench.panes.as_ref().unwrap().panes(), original);
    workbench.split_pane(Axis::Vertical, &state).unwrap();
    let split = workbench.workspace_view(&state);
    assert!(
        workbench
            .native("stack.redo", Value::Null, &state, &mut Vec::new())
            .is_err()
    );
    assert_eq!(workbench.workspace_view(&state), split);
}

#[test]
fn undo_skips_a_split_when_navigation_has_already_closed_its_only_layer() {
    let (mut workbench, state) = documents(&[7, 8]);
    let original = ids(&workbench, 1);
    native(&mut workbench, &state, "stack.split-right");
    let right = workbench.active_pane().unwrap().view_id;
    workbench
        .pages
        .open("workspace-search", json!({"pattern": "abc"}));
    workbench.sync_stack_pages().unwrap();
    native(&mut workbench, &state, "stack.split-right");
    assert!(workbench.pages.close(false));
    workbench.sync_stack_pages().unwrap();

    native(&mut workbench, &state, "stack.open-manager");
    let manager = workbench.stack_top(right).unwrap();
    native(&mut workbench, &state, "undo");
    assert_eq!(ids(&workbench, 1), original);
    assert_eq!(ids(&workbench, right), [manager]);
    assert_eq!(workbench.panes.as_ref().unwrap().panes().len(), 2);
}

#[test]
fn undo_restores_only_the_surviving_layers_of_a_move_after_page_navigation() {
    let (mut workbench, state) = documents(&[7, 8]);
    workbench
        .pages
        .open("workspace-search", json!({"pattern": "abc"}));
    workbench.sync_stack_pages().unwrap();
    native(&mut workbench, &state, "stack.open-manager");
    let original = ids(&workbench, 1);
    workbench
        .stack
        .manager_rows(1)
        .unwrap()
        .0
        .select(&original[1..3]);
    native(&mut workbench, &state, "stack.split-right");
    assert!(workbench.pages.close(false));
    workbench.sync_stack_pages().unwrap();
    workbench.focus_pane(1);
    native(&mut workbench, &state, "undo");
    assert_eq!(ids(&workbench, 1), [original[0], original[1], original[3]]);
    assert_eq!(workbench.panes.as_ref().unwrap().panes().len(), 1);
}

#[test]
fn undo_reopens_the_source_pane_when_navigation_closed_it_after_a_move() {
    let (mut workbench, state) = documents(&[7]);
    workbench
        .pages
        .open("workspace-search", json!({"pattern": "abc"}));
    workbench.sync_stack_pages().unwrap();
    native(&mut workbench, &state, "stack.split-right");
    let right = workbench.active_pane().unwrap().view_id;
    workbench.document_opened(right, 7, &state);
    let visit = workbench.stack_top(right).unwrap();
    workbench.render(&state, 80, 24).unwrap();
    native(&mut workbench, &state, "stack.move-left");
    workbench.focus_pane(right);
    assert!(workbench.pages.close(false));
    workbench.sync_stack_pages().unwrap();
    native(&mut workbench, &state, "stack.open-manager");
    native(&mut workbench, &state, "undo");
    assert_eq!(ids(&workbench, right), [visit]);
    assert_eq!(buffers(&workbench, 1), [7]);
}

#[test]
fn closing_workspace_search_and_undoing_the_split_restore_the_same_layer() {
    let (mut workbench, state) = documents(&[7]);
    workbench
        .pages
        .open("workspace-search", json!({"pattern": "abc"}));
    workbench.sync_stack_pages().unwrap();
    let search = workbench.stack_top(1).unwrap();
    native(&mut workbench, &state, "stack.split-right");
    let right = workbench.active_pane().unwrap().view_id;
    native(&mut workbench, &state, "workspace.search.close");
    assert!(workbench.stack_layer_view(search).is_none());

    native(&mut workbench, &state, "stack.open-manager");
    native(&mut workbench, &state, "undo");
    assert_eq!(ids(&workbench, right), [search]);
    workbench.focus_pane(1);
    native(&mut workbench, &state, "undo");
    assert_eq!(workbench.stack_layer_view(search), Some(1));
    assert_eq!(workbench.panes.as_ref().unwrap().panes().len(), 1);
}

#[test]
fn escape_and_back_keep_the_last_files_layer_when_exit_is_blocked() {
    let (mut workbench, mut state) = documents(&[7]);
    workbench.pages.open("files", Value::Null);
    workbench.sync_stack_pages().unwrap();
    native(&mut workbench, &state, "stack.split-right");
    let pane = workbench.active_pane().unwrap().view_id;
    let files = workbench.stack_top(pane).unwrap();
    workbench.focus_pane(1);
    native(&mut workbench, &state, "quit");
    let mut unsaved = state.buffers[0].clone();
    unsaved.id = 8;
    unsaved.modified = true;
    state.buffers.push(unsaved);

    let mut effects = Vec::new();
    workbench
        .native("data.escape", Value::Null, &state, &mut effects)
        .unwrap();
    workbench
        .host_request(
            HostRequest::Navigate {
                navigation: Navigation::Back,
            },
            &state,
            None,
            &mut effects,
        )
        .unwrap();
    assert!(matches!(
        effects.as_slice(),
        [Effect::Notice(_), Effect::Notice(_)]
    ));
    assert_eq!(workbench.stack_top(pane), Some(files));
    assert_eq!(workbench.pages.scope(), Some("files"));
}

#[test]
fn quitting_the_last_comparison_uses_the_workspace_document() {
    let (mut workbench, state) = documents(&[7]);
    workbench.panes.as_mut().unwrap().set_buffer(1, 8);
    let mut effects = Vec::new();
    workbench.request_stack_exit(
        workbench.active_pane().unwrap(),
        false,
        &state,
        &mut effects,
    );
    assert!(matches!(
        effects.as_slice(),
        [Effect::Command(CommandAction::Request {
            target: CommandTarget::Document { buffer_id: 7 },
            ..
        })]
    ));
    assert!(workbench.is_last_document_pane(7, &state));
}
