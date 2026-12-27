use super::*;
use zess_plugin::review::{ReviewDraft, ReviewDraftTarget};
use zess_protocol::workspace_view::{DocumentPanes, WorkspaceView};

#[test]
fn reconnect_confirms_the_original_review_publication_without_sending_the_draft_twice() {
    let phase = Arc::new(Phase::default());
    let draft = ReviewDraft {
        target: ReviewDraftTarget::Reply("C1".parse().unwrap()),
        body: "looks good".into(),
    };
    let state = view_state(
        BufferKind::Text { path: None },
        ViewContent::Text { lines: Vec::new() },
        &["global", "text"],
    );
    let mut registry = Registry::<()>::default();
    registry.register_action(
        "review-send",
        "Publish",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::Native,
    );
    registry.binding("global", "normal", &["s"], "review-send");
    let bindings = registry.binding_catalog();
    let first = ScriptedStream::new(
        phase.clone(),
        vec![(
            0,
            vec![
                ServerMessage::Attached {
                    server_instance: ServerInstanceId("server".into()),
                    context_epoch: 5,
                    documents: Vec::new(),
                    workspace_view: Some(WorkspaceView {
                        text_panes: Some(DocumentPanes::new(3, 7)),
                        review_drafts: vec![draft.clone()],
                        ..Default::default()
                    }),
                },
                snapshot_with_bindings(1, state.clone(), bindings.clone()),
                document_contents(),
            ],
        )],
        Some(4),
    );
    let initial_output = first.output.clone();
    let mut second = ScriptedStream::new(
        phase.clone(),
        vec![
            (
                0,
                vec![
                    attached(),
                    snapshot_with_bindings(2, state, bindings),
                    document_contents(),
                ],
            ),
            (10, vec![ServerMessage::Exited]),
        ],
        None,
    );
    second.reply = Box::new(|message| match message {
        ClientMessage::QueryOperation {
            request_id,
            server_instance,
        } => Some(ServerMessage::CommandResult {
            request_id,
            server_instance,
            result: OperationResult::Completed {
                outcome: CommandOutcome::Applied,
                state_revision: 2,
            },
        }),
        _ => None,
    });
    let resumed_output = second.output.clone();
    let send = || key(KeyCode::Char('s'));
    let mut terminal = ScriptedTerminal {
        phase,
        events: VecDeque::from([
            None,
            send(),
            send(),
            None,
            None,
            None,
            None,
            send(),
            None,
            None,
        ]),
        wait_at: Some(4),
        output: Vec::new(),
        mouse: false,
    };
    run_connection_with_devices(
        ScriptedFactory(VecDeque::from([first, second])),
        &[],
        &mut terminal,
        &mut UnusedClipboard,
    )
    .unwrap();
    let initial = messages(&initial_output);
    let published = initial
        .iter()
        .filter_map(|message| match message {
            ClientMessage::Command {
                request_id,
                action: CommandAction::PublishReview { drafts },
                ..
            } => Some((*request_id, drafts.as_slice())),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(published, [(RequestId(1), std::slice::from_ref(&draft))]);
    let resumed = messages(&resumed_output);
    assert!(resumed.iter().any(|message| matches!(
        message,
        ClientMessage::QueryOperation {
            request_id: RequestId(1),
            ..
        }
    )));
    assert!(!resumed.iter().any(|message| matches!(
        message,
        ClientMessage::Command {
            action: CommandAction::PublishReview { .. },
            ..
        }
    )));
    assert!(resumed.iter().any(|message|matches!(message,ClientMessage::SaveWorkspaceView{view} if view.review_drafts.is_empty())));
}
