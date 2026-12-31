use super::*;
use zess_protocol::document::{DocumentRequest, DocumentSnapshot};

fn mixed_stack() -> (Workbench, SessionSnapshot, Vec<u64>) {
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    let mut state = SessionSnapshot::default();
    for buffer_id in [7, 8] {
        state.workspace.buffers.push(buffer_id);
        state.buffers.push(zess_protocol::BufferSummary {
            id: buffer_id,
            kind: BufferKind::Text { path: None },
            modified: true,
            deleted: false,
            language: zess_protocol::LanguageCapabilities::default(),
            diagnostics: None,
        });
        workbench.documents.open(buffer_id);
        workbench.documents.mark_subscribed(buffer_id);
        workbench
            .documents
            .receive(DocumentEvent::Snapshot(DocumentSnapshot {
                buffer_id,
                version: 1,
                text: "before".into(),
                modified: true,
                language: None,
                path: None,
                readonly: false,
                history: zess_protocol::document::DocumentHistory::default(),
            }));
    }
    let text = workbench.stack.push(
        1,
        LayerContent::Document {
            buffer_id: 7,
            position: None,
        },
    );
    let diff = workbench.stack.push(
        1,
        LayerContent::ProjectDiff {
            buffer_ids: vec![7, 8],
            position: zess_protocol::workspace_view::ProjectPosition::default(),
        },
    );
    workbench.stack.push(
        1,
        LayerContent::Document {
            buffer_id: 7,
            position: None,
        },
    );
    (workbench, state, vec![text, diff])
}

const fn saved(buffer_id: u64) -> DocumentEvent {
    DocumentEvent::Saved {
        buffer_id,
        sequence: 1,
        version: 1,
    }
}

#[test]
fn write_quit_saves_a_clean_document_and_closes_only_the_original_layer() {
    for path in [None, Some("copy.txt".to_owned())] {
        let (mut workbench, state, ids) = mixed_stack();
        workbench
            .save_layers(vec![ids[0]], false, &state, &mut Vec::new())
            .unwrap();
        workbench.documents.requests();
        workbench.apply_document(saved(7), &state).unwrap();
        assert_eq!(workbench.documents.modified(7), Some(false));

        let top = workbench.stack_top(1);
        workbench.save_layer_as(ids[0], path.clone()).unwrap();
        assert_eq!(
            workbench.documents.requests(),
            [DocumentRequest::Save {
                buffer_id: 7,
                sequence: 2,
                version: 1,
                path,
            }]
        );
        assert_eq!(workbench.stack.layers[&1].len(), 3);
        workbench
            .apply_document(
                DocumentEvent::Saved {
                    buffer_id: 7,
                    sequence: 2,
                    version: 1,
                },
                &state,
            )
            .unwrap();
        assert_eq!(workbench.stack.layers[&1].len(), 2);
        assert_eq!(workbench.stack_top(1), top);
        assert!(workbench.stack_layer_view(ids[0]).is_none());
    }
}

#[test]
fn overlapping_layers_save_each_document_once_and_close_together() {
    let (mut workbench, state, ids) = mixed_stack();
    let remaining = workbench.stack_top(1);
    workbench
        .save_layers(ids, true, &state, &mut Vec::new())
        .unwrap();
    assert_eq!(
        workbench.documents.requests(),
        [7, 8].map(|buffer_id| DocumentRequest::Save {
            buffer_id,
            sequence: 1,
            version: 1,
            path: None,
        })
    );
    workbench.apply_document(saved(8), &state).unwrap();
    assert_eq!(workbench.stack.layers[&1].len(), 3);
    workbench.apply_document(saved(7), &state).unwrap();
    assert!(workbench.documents.requests().is_empty());
    assert_eq!(workbench.stack.layers[&1].len(), 1);
    assert_eq!(workbench.stack_top(1), remaining);
}

#[test]
fn editing_a_saved_document_while_another_is_pending_keeps_all_layers() {
    let (mut workbench, state, ids) = mixed_stack();
    workbench
        .save_layers(ids, true, &state, &mut Vec::new())
        .unwrap();
    workbench.documents.requests();
    workbench.apply_document(saved(7), &state).unwrap();
    workbench
        .documents
        .execute(7, 1, TextCommand::Append)
        .unwrap();
    assert!(workbench.documents.input(7, 1, "x").unwrap().changed);
    workbench.apply_document(saved(8), &state).unwrap();
    assert_eq!(workbench.stack.layers[&1].len(), 3);
    assert_eq!(workbench.documents.modified(7), Some(true));
}

#[test]
fn a_failed_save_keeps_all_layers_and_retry_writes_only_the_unsaved_document() {
    let (mut workbench, state, ids) = mixed_stack();
    workbench
        .save_layers(ids.clone(), true, &state, &mut Vec::new())
        .unwrap();
    workbench.documents.requests();
    workbench.apply_document(saved(7), &state).unwrap();
    workbench
        .apply_document(
            DocumentEvent::Failed {
                buffer_id: 8,
                sequence: 1,
                error: zess_error::ErrorReport {
                    message: "write failed".into(),
                    source: None,
                },
            },
            &state,
        )
        .unwrap();
    assert_eq!(workbench.stack.layers[&1].len(), 3);
    workbench
        .save_layers(ids, true, &state, &mut Vec::new())
        .unwrap();
    assert_eq!(
        workbench.documents.requests(),
        [DocumentRequest::Save {
            buffer_id: 8,
            sequence: 2,
            version: 1,
            path: None,
        }]
    );
}

fn push_modified_page(workbench: &mut Workbench, argument: Value) -> (u64, PageId) {
    workbench.pages.open("scripted", argument);
    let subscription_id = workbench.pages.subscription().unwrap();
    workbench.pages.apply(ResourceUpdate {
        cache: zess_protocol::resource::ResourceCacheUpdate::default(),
        kind: ResourceUpdateKind::Page,
        subscription_id,
        generation: 0,
        document_scoped: false,
        metadata: None,
        document: None,
        output: zess_plugin::PluginOutput {
            modified: Some(true),
            ..Default::default()
        },
    });
    let position = workbench.pages.stack_positions().pop().unwrap();
    let model = position.model_id();
    let id = workbench
        .stack
        .push(1, LayerContent::Page(Box::new(position)));
    workbench.pages.suspend();
    workbench.stack.push(
        1,
        LayerContent::Document {
            buffer_id: 7,
            position: None,
        },
    );

    (id, model)
}

fn stack_with_script_page() -> (Workbench, SessionSnapshot, u64, PageId) {
    let (mut workbench, state, _) = mixed_stack();
    let (id, model) = push_modified_page(&mut workbench, Value::Null);
    (workbench, state, id, model)
}

#[test]
fn force_closing_the_entire_stack_exits_with_only_its_dirty_targets() {
    let (mut workbench, mut state, _, model) = stack_with_script_page();
    let mut unrelated = state.buffers[0].clone();
    unrelated.id = 9;
    state.buffers.push(unrelated);
    state.workspace.buffers.push(9);

    let ids = workbench.stack.layers[&1]
        .iter()
        .map(|layer| layer.id)
        .collect::<Vec<_>>();
    let mut effects = Vec::new();
    workbench
        .remove_layers(&ids, true, &state, &mut effects)
        .unwrap();
    assert!(
        matches!(effects.as_slice(), [Effect::Command(CommandAction::ForceClientExit { buffers, models })] if buffers == &[7, 8] && models == &[model])
    );
}

#[test]
fn pages_save_one_at_a_time_and_close_together_after_the_last_receipt() {
    let (mut workbench, state, first, first_model) = stack_with_script_page();
    let (second, second_model) = push_modified_page(&mut workbench, json!("second"));
    let mut effects = Vec::new();
    workbench
        .save_layers(vec![first, second], true, &state, &mut effects)
        .unwrap();
    for expected in [first_model, second_model] {
        assert!(
            matches!(effects.as_slice(), [Effect::Command(CommandAction::SavePage { model })] if *model == expected)
        );
        assert_eq!(workbench.stack_layer_view(first), Some(1));
        assert_eq!(workbench.stack_layer_view(second), Some(1));
        effects.clear();
        workbench.stack_page_saved(expected, true);
        workbench.finish_stack_save(&state, &mut effects).unwrap();
    }
    assert!(workbench.stack_layer_view(first).is_none());
    assert!(workbench.stack_layer_view(second).is_none());
}

#[test]
fn cancelling_a_page_save_stops_the_batch_and_keeps_unsaved_pages_for_retry() {
    let (mut workbench, state, first, first_model) = stack_with_script_page();
    let (second, second_model) = push_modified_page(&mut workbench, json!("second"));
    let document = workbench.stack.layers[&1][0].id;
    let ids = vec![first, second, document];
    let mut effects = Vec::new();
    workbench
        .save_layers(ids.clone(), true, &state, &mut effects)
        .unwrap();
    assert!(
        matches!(effects.as_slice(), [Effect::Command(CommandAction::SavePage { model })] if *model == first_model)
    );
    effects.clear();
    workbench.documents.requests();
    workbench.stack_page_saved(first_model, false);
    workbench.finish_stack_save(&state, &mut effects).unwrap();
    assert!(effects.is_empty());
    assert!(
        workbench
            .apply_document(saved(7), &state)
            .unwrap()
            .is_empty()
    );
    assert!(workbench.pages.modified(first_model));
    assert!(workbench.pages.modified(second_model));
    for &id in &ids {
        assert_eq!(workbench.stack_layer_view(id), Some(1));
    }

    workbench
        .save_layers(ids, true, &state, &mut effects)
        .unwrap();
    assert!(workbench.documents.requests().is_empty());
    assert!(
        matches!(effects.as_slice(), [Effect::Command(CommandAction::SavePage { model })] if *model == first_model)
    );
}

#[test]
fn undo_waits_for_an_in_flight_discard_before_restoring_the_layer() {
    let (mut workbench, state, ids) = mixed_stack();
    let mut effects = Vec::new();
    workbench
        .remove_layers(&ids, true, &state, &mut effects)
        .unwrap();
    workbench.documents.reload_submitted(8);
    assert!(
        workbench
            .native("buffer", json!({"argument": "8"}), &state, &mut effects)
            .is_err()
    );
    assert!(
        workbench
            .native("stack.undo", Value::Null, &state, &mut effects)
            .is_err()
    );
    assert!(workbench.stack_layer_view(ids[1]).is_none());

    workbench.scratch_discard_result(8);
    workbench
        .native("stack.undo", Value::Null, &state, &mut effects)
        .unwrap();
    assert!(!workbench.stack_documents().contains(&8));
}

#[test]
fn reopening_a_document_cancels_a_queued_discard_before_the_next_edit() {
    use crate::client_commands::{ClientCommands, OperationCompletion};
    use zess_protocol::{ClientMessage, resource::ResourceRequest};

    let (mut workbench, state, ids) = mixed_stack();
    let mut commands = ClientCommands::new();
    let mut effects = Vec::new();
    workbench
        .remove_layers(&ids, true, &state, &mut effects)
        .unwrap();
    let Some(Effect::Command(action @ CommandAction::DiscardDocument { buffer_id: 8 })) =
        effects.pop()
    else {
        panic!("removing the last diff entry should request a discard");
    };
    let completion = OperationCompletion::for_action(&action, &workbench);
    commands.enqueue(action, completion, &workbench);
    commands.update_stack_documents(&mut workbench);
    assert!(!commands.is_idle());

    workbench.document_opened(1, 8, &state);
    let Some(ClientMessage::Resource {
        request: ResourceRequest::StackDocuments { buffers },
    }) = commands.update_stack_documents(&mut workbench)
    else {
        panic!("reopening the document should register its editing entry");
    };
    assert_eq!(buffers, [7, 8]);
    assert!(commands.is_idle());
    workbench
        .documents
        .execute(8, 1, TextCommand::Append)
        .unwrap();
    assert!(workbench.documents.input(8, 1, "x").unwrap().changed);
}

#[test]
fn forced_removal_discards_only_documents_without_another_local_entry() {
    let (mut workbench, state, ids) = mixed_stack();
    let mut effects = Vec::new();
    workbench
        .remove_layers(&ids[..1], false, &state, &mut effects)
        .unwrap();
    assert!(
        workbench
            .remove_layers(&ids[1..], false, &state, &mut effects)
            .is_err()
    );
    assert!(effects.is_empty());
    workbench
        .remove_layers(&ids[1..], true, &state, &mut effects)
        .unwrap();
    assert!(matches!(
        effects.as_slice(),
        [Effect::Command(CommandAction::DiscardDocument {
            buffer_id: 8
        })]
    ));
}
