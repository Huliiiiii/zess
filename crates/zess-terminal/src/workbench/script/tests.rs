use super::*;
use zess_plugin::{CommandImplementation, CommandInvocation, CommandScope, Registry};
use zess_protocol::{BufferSummary, TextRange, document::DocumentSnapshot};

fn document() -> (Workbench, SessionSnapshot) {
    let state = SessionSnapshot {
        buffers: vec![BufferSummary {
            id: 7,
            kind: BufferKind::Text { path: None },
            modified: false,
            deleted: false,
            language: LanguageCapabilities::default(),
            diagnostics: None,
        }],
        ..Default::default()
    };
    let mut workbench = Workbench::default();
    let mut registry = Registry::<()>::default();
    registry.register_action(
        "inspect",
        "Inspect selection",
        CommandScope::Workspace,
        CommandImplementation::External(()),
    );
    workbench.set_catalog(registry.binding_catalog());
    workbench
        .restore(
            &WorkspaceView {
                text_panes: Some(DocumentPanes::new(1, 7)),
                ..Default::default()
            },
            &state,
        )
        .unwrap();
    workbench.synchronize(&state);
    workbench
        .apply_document(
            DocumentEvent::Snapshot(DocumentSnapshot {
                buffer_id: 7,
                version: 33,
                modified: false,
                readonly: false,
                language: None,
                path: None,
                text: "a字c".into(),
                history: zess_protocol::document::DocumentHistory::default(),
            }),
            &state,
        )
        .unwrap();
    (workbench, state)
}

#[test]
fn a_script_invocation_freezes_the_selection_of_the_active_split() {
    let (mut workbench, state) = document();
    workbench.split_pane(Axis::Vertical, &state).unwrap();
    let split = workbench.active_document(&state).unwrap();
    assert_ne!(split.view_id, 1);
    workbench
        .native("move-right", Value::Null, &state, &mut Vec::new())
        .unwrap();
    let mut effects = Vec::new();
    workbench
        .command(
            CommandInvocation {
                name: "inspect".into(),
                argument: None,
            },
            &state,
            &mut effects,
        )
        .unwrap();
    workbench
        .native("move-right", Value::Null, &state, &mut Vec::new())
        .unwrap();
    let [
        Effect::Command(CommandAction::Invoke {
            document: Some(document),
            ..
        }),
    ] = effects.as_slice()
    else {
        panic!("expected a script command with its document selection");
    };
    assert_eq!(
        document,
        &ScriptDocument {
            version: 33,
            origin: DocumentOrigin {
                view_id: split.view_id,
                selection: DocumentSelection {
                    ranges: vec![TextRange { anchor: 1, head: 2 }],
                    primary: 0
                }
            }
        }
    );
}

#[test]
fn an_unacknowledged_edit_keeps_the_invoking_selection_until_the_receipt() {
    use zess_protocol::document::DocumentRequest;

    for (next, changed) in [("move-right", false), ("delete", true)] {
        let (mut workbench, state) = document();
        workbench
            .native("delete", Value::Null, &state, &mut Vec::new())
            .unwrap();
        let mut effects = Vec::new();
        workbench
            .command(
                CommandInvocation {
                    name: "inspect".into(),
                    argument: None,
                },
                &state,
                &mut effects,
            )
            .unwrap();
        let Some(Effect::PendingScript(script)) = effects.pop() else {
            panic!("the script must wait for the preceding edit receipt");
        };
        workbench
            .native(next, Value::Null, &state, &mut Vec::new())
            .unwrap();
        let mut version = 33;
        while !workbench.documents.command_ready(7) {
            let requests = workbench.documents.requests();
            let sequence = requests
                .into_iter()
                .find_map(|request| match request {
                    DocumentRequest::Edit { sequence, .. }
                    | DocumentRequest::History { sequence, .. } => Some(sequence),
                    _ => None,
                })
                .expect("the pending change must have a document request");
            version += 1;
            workbench
                .apply_document(
                    DocumentEvent::Applied {
                        buffer_id: 7,
                        sequence,
                        version,
                        modified: true,
                    },
                    &state,
                )
                .unwrap();
        }
        let action = script.prepare(&workbench.documents);
        if changed {
            assert!(action.is_none());
        } else {
            let Some(CommandAction::Invoke {
                document: Some(snapshot),
                ..
            }) = action
            else {
                panic!("moving the cursor should preserve the queued invocation");
            };
            assert_eq!(snapshot.version, version);
            assert_eq!(snapshot.origin.view_id, 1);
            assert_eq!(
                snapshot.origin.selection.ranges,
                [TextRange { anchor: 0, head: 1 }]
            );
        }
    }
}
