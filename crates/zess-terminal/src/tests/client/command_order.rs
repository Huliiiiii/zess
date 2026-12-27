use zess_plugin::{HostRequest, ItemSelection, PluginOutput};
use zess_protocol::{
    CommandOutcome,
    resource::{PageMetadata, ResourceEvent, ResourceRequest, ResourceUpdate},
};
use zess_ui::{Display, DisplayRow};

use super::*;

#[test]
fn a_late_directory_page_does_not_interrupt_document_edits() {
    for page in [
        zess_plugin::DirectoryPage::Git,
        zess_plugin::DirectoryPage::Files,
    ] {
        let phase = Arc::new(Phase::default());
        let mut discovered = document_snapshot(2);
        let ServerMessage::Snapshot { state, .. } = &mut discovered else {
            unreachable!()
        };
        state.client_actions.push(zess_protocol::ClientAction {
            id: 42,
            kind: zess_protocol::ClientActionKind::OpenDirectoryPage { page },
        });
        let stream = ScriptedStream::new(
            phase.clone(),
            vec![
                (
                    0,
                    vec![attached(), document_snapshot(1), document_contents()],
                ),
                (1, vec![discovered]),
                (5, vec![ServerMessage::Exited]),
            ],
            None,
        );
        let output = stream.output.clone();
        let mut terminal = ScriptedTerminal {
            phase,
            events: VecDeque::from([
                Some(Event::Paste("before".into())),
                None,
                None,
                Some(Event::Paste("after".into())),
                None,
            ]),
            wait_at: None,
            output: Vec::new(),
            mouse: false,
        };
        run_connection_with_devices(
            ScriptedFactory(VecDeque::from([stream])),
            &[".".into(), "note.txt".into()],
            &mut terminal,
            &mut UnusedClipboard,
        )
        .unwrap();
        let sent = messages(&output);
        assert!(sent.iter().any(|message| matches!(
            message,
            ClientMessage::Command {
                action: CommandAction::AcknowledgeClientAction { action_id: 42 },
                ..
            }
        )));
        let display = zess_ui::AnsiText::parse(&String::from_utf8_lossy(&terminal.output));
        assert!(
            display.rows.iter().any(|row| {
                row.spans
                    .iter()
                    .map(|span| span.text.as_str())
                    .collect::<String>()
                    .contains("beforeafter")
            }),
            "{page:?}"
        );
    }
}

#[test]
fn opening_a_page_subscribes_before_reporting_its_input_and_selection() {
    use zess_protocol::editor_events::{EditorEvent, EditorHooks, EventSource};

    let mut registry = Registry::<()>::default();
    registry.register_action(
        "files",
        "",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::Request(HostRequest::OpenBuffer {
            focus: false,
            kind: "files".into(),
            argument: serde_json::Value::Null,
        }),
    );
    registry.binding("global", "normal", &["f"], "files");
    let mut state = view_state(
        BufferKind::Text { path: None },
        ViewContent::Text { lines: Vec::new() },
        &["global", "text"],
    );
    state.editor_hooks = EditorHooks {
        input: true,
        selection_changed: true,
    };
    let phase = Arc::new(Phase::default());
    let stream = ScriptedStream::new(
        phase.clone(),
        vec![
            (
                0,
                vec![
                    attached(),
                    snapshot_with_bindings(1, state, registry.binding_catalog()),
                    document_contents(),
                ],
            ),
            (2, vec![ServerMessage::Exited]),
        ],
        None,
    );
    let output = stream.output.clone();
    let mut terminal = ScriptedTerminal {
        phase,
        events: VecDeque::from([key(KeyCode::Char('f')), None]),
        wait_at: None,
        output: Vec::new(),
        mouse: false,
    };
    run_connection_with_devices(
        ScriptedFactory(VecDeque::from([stream])),
        &[],
        &mut terminal,
        &mut UnusedClipboard,
    )
    .unwrap();

    let mut files = None;
    let mut observed = Vec::new();
    for message in messages(&output) {
        match message {
            ClientMessage::Resource {
                request:
                    ResourceRequest::Subscribe {
                        subscription_id,
                        source,
                        ..
                    },
            } if source.kind.as_str() == "files" => files = Some(subscription_id),
            ClientMessage::Command {
                action:
                    CommandAction::Observe {
                        source:
                            EventSource::Page {
                                subscription_id, ..
                            },
                        event,
                    },
                ..
            } => {
                assert_eq!(files, Some(subscription_id));
                observed.push(event);
            }
            _ => {}
        }
    }
    assert!(
        matches!(observed.as_slice(), [EditorEvent::Input { key }, EditorEvent::SelectionChanged { .. }] if key == "f")
    );
}

#[test]
fn the_manager_keeps_files_until_all_edits_finish() {
    use crate::client_commands::OperationCompletion;

    let state = view_state(
        BufferKind::Text { path: None },
        ViewContent::Text { lines: Vec::new() },
        &["global", "text"],
    );
    let mut registry = Registry::<()>::default();
    registry.buffer_command("files.delete", "", "files", "delete");
    let mut workbench = workbench::Workbench::default();
    workbench.set_catalog(registry.binding_catalog());
    workbench.synchronize(&state);
    workbench
        .apply_request(
            HostRequest::OpenBuffer {
                focus: false,
                kind: "files".into(),
                argument: serde_json::Value::Null,
            },
            &state,
        )
        .unwrap();
    let delete = CommandAction::Invoke {
        target: workbench.pages.command_target(None).unwrap(),
        name: "files.delete".into(),
        argument: serde_json::Value::Null,
    };
    let deletion = OperationCompletion::for_action(&delete, &workbench);
    assert!(
        workbench
            .pages
            .modified(workbench.pages.active_page_id().unwrap())
    );
    let create = workbench
        .pages
        .submit_input("create", None, "new.txt", false)
        .unwrap();
    let creation = OperationCompletion::for_action(&create, &workbench);
    let find = workbench
        .pages
        .submit_input("find", None, "query", false)
        .unwrap();
    let _search = OperationCompletion::for_action(&find, &workbench);

    let action = |name: &str| HostRequest::Action {
        name: name.into(),
        argument: serde_json::Value::Null,
    };
    workbench
        .apply_request(action("stack.open-manager"), &state)
        .unwrap();
    workbench
        .apply_request(action("data.move-down"), &state)
        .unwrap();
    assert!(workbench.apply_request(action("delete"), &state).is_err());
    drop(deletion);
    assert!(workbench.apply_request(action("delete"), &state).is_err());
    drop(creation);
    workbench.apply_request(action("delete"), &state).unwrap();
    assert_eq!(workbench.workspace_view(&state).stack_pages().count(), 0);
}

#[test]
fn a_submitted_force_exit_blocks_edits_until_failure() {
    let phase = Arc::new(Phase::default());
    let state = view_state(
        BufferKind::Text { path: None },
        ViewContent::Text { lines: Vec::new() },
        &["global", "text"],
    );
    let mut registry = Registry::<()>::default();
    registry.register_action(
        "quit!",
        "",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::Native,
    );
    registry.binding("global", "normal", &["q"], "quit!");
    let events = VecDeque::from([
        key(KeyCode::Char('q')),
        None,
        Some(Event::Paste("blocked".into())),
        None,
        None,
        Some(Event::Paste("accepted".into())),
        None,
        None,
    ]);
    let stream = ScriptedStream::new(
        phase.clone(),
        vec![
            (
                0,
                vec![
                    attached(),
                    snapshot_with_bindings(1, state, registry.binding_catalog()),
                    document_contents(),
                ],
            ),
            (
                4,
                vec![ServerMessage::CommandResult {
                    request_id: RequestId(1),
                    server_instance: ServerInstanceId("server".into()),
                    result: OperationResult::Completed {
                        outcome: CommandOutcome::Failed {
                            error: zess_error::ErrorReport::message("exit failed"),
                        },
                        state_revision: 1,
                    },
                }],
            ),
            (events.len(), vec![ServerMessage::Exited]),
        ],
        None,
    );
    let output = stream.output.clone();
    let mut terminal = ScriptedTerminal {
        phase,
        events,
        wait_at: None,
        output: Vec::new(),
        mouse: false,
    };
    run_connection_with_devices(
        ScriptedFactory(VecDeque::from([stream])),
        &[],
        &mut terminal,
        &mut UnusedClipboard,
    )
    .unwrap();
    let sent = messages(&output);
    assert!(sent.iter().any(|message| matches!(
        message,
        ClientMessage::Command {
            request_id: RequestId(1),
            action: CommandAction::ForceClientExit { .. },
            ..
        }
    )));
    let edits = sent
        .iter()
        .filter_map(|message| match message {
            ClientMessage::Document(DocumentRequest::Edit { changes, .. }) => {
                Some(changes.as_slice())
            }
            _ => None,
        })
        .flatten()
        .collect::<Vec<_>>();
    assert_eq!(
        edits,
        [&DocumentChange {
            start: 0,
            end: 0,
            insert: "accepted".into()
        }]
    );
}

fn exit_target(message: &ClientMessage) -> Option<&CommandTarget> {
    match message {
        ClientMessage::Command {
            action: CommandAction::StopSession { target },
            ..
        } => Some(target),
        _ => None,
    }
}

fn editor_snapshot(buffer_id: u64, text: &str) -> DocumentEvent {
    let ServerMessage::Document(DocumentEvent::Snapshot(mut snapshot)) = document_contents() else {
        unreachable!()
    };
    snapshot.buffer_id = buffer_id;
    snapshot.text = text.into();
    DocumentEvent::Snapshot(snapshot)
}

fn commit_editor_bindings() -> zess_plugin::BindingCatalog {
    let mut registry = Registry::<()>::default();
    registry.register_action(
        "commit",
        "",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::Request(HostRequest::Action {
            name: "git".into(),
            argument: serde_json::json!({"argument": "commit"}),
        }),
    );
    registry.binding("global", "normal", &["c"], "commit");
    registry.register_action(
        "external-commit",
        "",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::External(()),
    );
    registry.binding("global", "normal", &["v"], "external-commit");
    for (mode, keys, command) in [
        ("normal", &["x"][..], "exit"),
        ("normal", &["q"], "quit"),
        ("normal", &["Q"], "quit!"),
        ("normal", &[":"], "command-prompt"),
        ("prompt", &["Esc"], "prompt.cancel"),
        ("normal", &["g", "g"], "goto-file-start"),
        ("normal", &["i"], "insert"),
        ("normal", &["l"], "move-right"),
        ("prompt", &["Enter"], "prompt.submit"),
        ("normal", &["d"], "delete"),
    ] {
        registry.register_action(
            command,
            command,
            zess_plugin::CommandScope::Workspace,
            CommandImplementation::Native,
        );
        registry.binding("global", mode, keys, command);
    }
    registry.register_command_line("quit!", "q!");
    registry.binding_catalog()
}

fn run_commit_editor(
    keys: &[KeyCode],
    read_reply: Option<DocumentEvent>,
) -> (Vec<ClientMessage>, String) {
    let mut events = VecDeque::from([None, None, None]);
    events.extend(keys.iter().copied().map(key));
    run_commit_input('c', events, CommitReply::Open(read_reply))
}

enum CommitReply {
    Open(Option<DocumentEvent>),
    Abort(OperationResult),
    RejectSecondCommit,
    ResyncDuringReplay,
}

fn commit_result(id: u64, result: OperationResult) -> ServerMessage {
    ServerMessage::CommandResult {
        request_id: RequestId(id),
        server_instance: ServerInstanceId("server".into()),
        result,
    }
}

fn run_commit_input(
    trigger: char,
    mut events: VecDeque<Option<Event>>,
    reply: CommitReply,
) -> (Vec<ClientMessage>, String) {
    let mut state = view_state(
        BufferKind::Text { path: None },
        ViewContent::Text { lines: Vec::new() },
        &["global", "text"],
    );
    let bindings = commit_editor_bindings();
    events.push_front(key(KeyCode::Char(trigger)));
    events.extend([None, None, None, None, None]);
    let initial = snapshot_with_bindings(1, state.clone(), bindings.clone());
    state.buffers.push(BufferSummary {
        id: 8,
        kind: BufferKind::Text {
            path: Some(".git/COMMIT_EDITMSG".into()),
        },
        modified: false,
        deleted: false,
        lsp: zess_protocol::LanguageServerCapabilities::default(),
        diagnostics: None,
    });
    state.client_actions.push(zess_protocol::ClientAction {
        id: 9,
        kind: zess_protocol::ClientActionKind::OpenFileLayer { buffer_id: 8 },
    });
    let mut batches = vec![(
        0,
        vec![
            attached(),
            initial,
            ServerMessage::Document(editor_snapshot(7, "\nsource text")),
        ],
    )];
    let opening = |phase| {
        (
            phase,
            vec![
                commit_result(1, OperationResult::Pending),
                snapshot_with_bindings(2, state.clone(), bindings.clone()),
            ],
        )
    };
    let mut interrupt_edit = None;
    match reply {
        CommitReply::Open(document) => {
            batches.push(opening(3));
            if let Some(document) = document {
                batches.push((events.len() - 3, vec![ServerMessage::Document(document)]));
            }
        }
        CommitReply::Abort(result) => batches.push((3, vec![commit_result(1, result)])),
        CommitReply::RejectSecondCommit => {
            batches.push(opening(4));
            batches.push((
                5,
                vec![
                    commit_result(
                        2,
                        OperationResult::Completed {
                            outcome: CommandOutcome::Failed {
                                error: zess_error::ErrorReport::message("Git is busy"),
                            },
                            state_revision: 2,
                        },
                    ),
                    ServerMessage::Document(editor_snapshot(8, "base")),
                ],
            ));
        }
        CommitReply::ResyncDuringReplay => {
            batches.push(opening(3));
            batches.push((7, vec![ServerMessage::Document(editor_snapshot(8, "base"))]));
            interrupt_edit = Some(ServerMessage::Delta {
                session_id: SessionId("session".into()),
                server_instance: ServerInstanceId("server".into()),
                base_revision: 3,
                state_revision: 4,
                delta: zess_protocol::SessionDelta::between(&state, &state),
            });
            batches.push((
                8,
                vec![
                    snapshot_with_bindings(4, state, bindings),
                    ServerMessage::Document(DocumentEvent::Applied {
                        buffer_id: 8,
                        sequence: 1,
                        version: 2,
                        modified: true,
                    }),
                ],
            ));
        }
    }
    run_commit_exchange(events, batches, interrupt_edit)
}

fn run_commit_exchange(
    events: VecDeque<Option<Event>>,
    mut batches: Vec<(usize, Vec<ServerMessage>)>,
    mut interrupt_edit: Option<ServerMessage>,
) -> (Vec<ClientMessage>, String) {
    let phase = Arc::new(Phase::default());
    batches.push((events.len(), vec![ServerMessage::Exited]));
    let mut stream = ScriptedStream::new(phase.clone(), batches, None);
    stream.reply = Box::new(move |message| match message {
        ClientMessage::Document(DocumentRequest::Edit { .. }) if interrupt_edit.is_some() => {
            interrupt_edit.take()
        }
        ClientMessage::Document(
            DocumentRequest::Edit {
                buffer_id,
                sequence,
                base_version,
                ..
            }
            | DocumentRequest::History {
                buffer_id,
                sequence,
                base_version,
                ..
            },
        ) => Some(ServerMessage::Document(DocumentEvent::Applied {
            buffer_id,
            sequence,
            version: base_version + 1,
            modified: true,
        })),
        _ => None,
    });
    let output = stream.output.clone();
    let mut terminal = ScriptedTerminal {
        phase,
        events,
        wait_at: None,
        output: Vec::new(),
        mouse: false,
    };
    run_connection_with_devices(
        ScriptedFactory(VecDeque::from([stream])),
        &[],
        &mut terminal,
        &mut UnusedClipboard,
    )
    .unwrap();

    (
        messages(&output),
        String::from_utf8(terminal.output).unwrap(),
    )
}

fn assert_commit_cancelled(sent: &[ClientMessage]) {
    assert!(sent.iter().any(|message| matches!(
        message,
        ClientMessage::Document(DocumentRequest::Read { buffer_id: 8 })
    )));
    let closes = sent
        .iter()
        .filter_map(|message| match message {
            ClientMessage::Command {
                action: CommandAction::ClosePageDocument { buffer_id, force },
                ..
            } => Some((*buffer_id, *force)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(closes, [(8, true)]);
}

#[test]
fn a_commit_message_replaces_the_previous_document_without_clearing_it_first() {
    let (_, output) = run_commit_editor(&[], Some(editor_snapshot(8, "\nmessage text")));
    let mut frames = output.split("\x1b[?2026l");
    frames.find(|frame| frame.contains("source text")).unwrap();
    let next_row_update = frames.find(|frame| frame.contains("\x1b[2;")).unwrap();
    assert!(
        next_row_update.contains("message text"),
        "{next_row_update:?}"
    );
}

#[test]
fn cancelling_the_command_prompt_clears_it_while_the_commit_message_is_loading() {
    let (_, output) = run_commit_editor(&[KeyCode::Char(':'), KeyCode::Esc], None);
    let (_, after_prompt) = output.split_once("\x1b[?25h").unwrap();
    assert!(after_prompt.contains("\x1b[24;1H"), "{after_prompt:?}");
}

#[test]
fn a_prefix_shows_its_bindings_while_the_commit_message_is_loading() {
    let (_, output) = run_commit_editor(&[KeyCode::Char('g')], None);
    assert!(output.contains("goto-file-start"));
}

#[test]
fn editing_keys_do_not_modify_the_previous_document_while_the_commit_message_is_loading() {
    let (sent, output) = run_commit_editor(&['i', 'd'].map(KeyCode::Char), None);
    let (_, after_source) = output.split_once("source text").unwrap();
    let (_, after_frame) = after_source.split_once("\x1b[?2026l").unwrap();
    assert!(after_frame.contains("\x1b[2;1H"));
    assert!(sent.iter().all(|message| !matches!(
        message,
        ClientMessage::Document(DocumentRequest::Edit { .. })
    )));
}

fn edited_commit_message(sent: Vec<ClientMessage>) -> String {
    let mut text = String::from("base");
    for message in sent {
        if let ClientMessage::Document(DocumentRequest::Edit {
            buffer_id, changes, ..
        }) = message
        {
            assert_eq!(buffer_id, 8);
            for change in changes.into_iter().rev() {
                text.replace_range(change.start..change.end, &change.insert);
            }
        }
    }
    text
}

#[test]
fn commit_input_keeps_its_target_and_order_until_the_message_arrives() {
    for (keys, expected) in [
        ("i:q!", ":q!Pastebase"),
        ("ggiZ", "ZPastebase"),
        ("2liZ", "baZPastese"),
        ("", "bPastease"),
    ] {
        let mut events = keys
            .chars()
            .map(|c| key(KeyCode::Char(c)))
            .collect::<VecDeque<_>>();
        events.push_back(Some(Event::Paste("Paste".into())));
        let (sent, _) = run_commit_input(
            'c',
            events,
            CommitReply::Open(Some(editor_snapshot(8, "base"))),
        );
        assert_eq!(edited_commit_message(sent), expected, "{keys}");
    }
}

#[test]
fn a_file_layer_opened_by_an_external_command_replays_the_first_edit_and_following_input() {
    let events = VecDeque::from([
        None,
        None,
        key(KeyCode::Char('i')),
        key(KeyCode::Char('Z')),
        Some(Event::Paste("Paste".into())),
    ]);
    let (sent, _) = run_commit_input(
        'v',
        events,
        CommitReply::Open(Some(editor_snapshot(8, "base"))),
    );
    assert!(sent.iter().any(|message| matches!(
        message,
        ClientMessage::Command {
            action: CommandAction::Invoke { name, .. },
            ..
        } if name == "external-commit"
    )));
    assert_eq!(edited_commit_message(sent), "ZPastebase");
}

#[test]
fn a_rejected_commit_does_not_send_input_to_an_earlier_external_command() {
    let events = VecDeque::from([
        key(KeyCode::Char('c')),
        key(KeyCode::Char('i')),
        key(KeyCode::Char('Z')),
        key(KeyCode::Char('i')),
        key(KeyCode::Char('Y')),
    ]);
    let (sent, _) = run_commit_input('v', events, CommitReply::RejectSecondCommit);
    assert!(sent.iter().any(|message| matches!(
        message,
        ClientMessage::Command {
            request_id: RequestId(2),
            action: CommandAction::Request { request: HostRequest::Action { name, .. }, .. },
            ..
        } if name == "git"
    )));
    assert_eq!(edited_commit_message(sent), "Ybase");
}

#[test]
fn a_paste_during_resync_follows_the_remaining_file_input() {
    let events = VecDeque::from([
        None,
        None,
        key(KeyCode::Char('i')),
        key(KeyCode::Char('Z')),
        key(KeyCode::Char('Y')),
        key(KeyCode::Char('W')),
        Some(Event::Paste("X".into())),
    ]);
    let (sent, _) = run_commit_input('c', events, CommitReply::ResyncDuringReplay);
    assert!(
        sent.iter()
            .any(|message| matches!(message, ClientMessage::Resync { .. }))
    );
    assert_eq!(edited_commit_message(sent), "ZYWXbase");
}

#[test]
fn an_aborted_commit_drops_its_input_and_releases_the_previous_document() {
    for result in [
        OperationResult::Unknown,
        OperationResult::Completed {
            outcome: CommandOutcome::Failed {
                error: zess_error::ErrorReport::message("commit failed"),
            },
            state_revision: 1,
        },
    ] {
        let events = VecDeque::from([
            key(KeyCode::Char('i')),
            Some(Event::Paste("discard".into())),
            key(KeyCode::Char('i')),
            Some(Event::Paste("keep".into())),
        ]);
        let (sent, _) = run_commit_input('c', events, CommitReply::Abort(result));
        let edits = sent
            .iter()
            .filter_map(|message| match message {
                ClientMessage::Document(DocumentRequest::Edit {
                    buffer_id, changes, ..
                }) => Some((*buffer_id, changes.as_slice())),
                _ => None,
            })
            .collect::<Vec<_>>();
        let expected = [DocumentChange {
            start: 0,
            end: 0,
            insert: "keep".into(),
        }];
        assert_eq!(edits, [(7, expected.as_slice())]);
    }
}

#[test]
fn the_command_prompt_can_cancel_a_commit_before_the_message_arrives() {
    let events = VecDeque::from([
        key(KeyCode::Char(':')),
        Some(Event::Paste("q!".into())),
        key(KeyCode::Enter),
    ]);
    let (sent, _) = run_commit_input('c', events, CommitReply::Open(None));
    assert_commit_cancelled(&sent);
}

#[test]
fn a_queued_exit_allows_cancelling_a_commit_while_the_message_is_loading() {
    let (sent, _) = run_commit_editor(&['x', 'q', 'Q'].map(KeyCode::Char), None);
    assert!(sent.iter().all(|message| exit_target(message).is_none()));
    assert_commit_cancelled(&sent);
}

#[test]
fn failing_to_load_the_commit_message_cancels_the_commit() {
    let (sent, _) = run_commit_editor(
        &['i', 'Z'].map(KeyCode::Char),
        Some(DocumentEvent::Failed {
            buffer_id: 8,
            sequence: 0,
            error: zess_error::ErrorReport::message("file unavailable"),
        }),
    );
    assert_commit_cancelled(&sent);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The scripted exchange lets the page prompt complete while a conflict blocks exit, then checks that acknowledgment and selection precede exit."
)]
fn a_page_prompt_completes_while_exit_waits_for_conflict_resolution() {
    let phase = Arc::new(Phase::default());
    let state = view_state(
        BufferKind::Text { path: None },
        ViewContent::Text { lines: Vec::new() },
        &["global", "text"],
    );
    let mut registry = Registry::<()>::default();
    registry.register_command(
        "files",
        "",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::Request(HostRequest::OpenBuffer {
            focus: false,
            kind: "files".into(),
            argument: serde_json::json!({}),
        }),
    );
    registry.register_command(
        "files.create",
        "",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::BufferEvent {
            kind: "files".into(),
            event: "create".into(),
        },
    );
    for command in ["exit", "document.use-workspace"] {
        registry.register_command(
            command,
            "",
            zess_plugin::CommandScope::Workspace,
            CommandImplementation::Native,
        );
    }
    for (scope, mode, key, command) in [
        ("global", "normal", ":", "command-prompt"),
        ("global", "normal", "o", "files"),
        ("files", "normal", "c", "files.create"),
        ("files", "normal", "j", "data.move-down"),
        ("files", "normal", "Esc", "data.escape"),
        ("global", "prompt", "Enter", "prompt.submit"),
    ] {
        registry.binding(scope, mode, &[key], command);
    }
    for command in [
        "command-prompt",
        "data.move-down",
        "data.escape",
        "prompt.submit",
    ] {
        registry.register_action(
            command,
            "",
            zess_plugin::CommandScope::Workspace,
            CommandImplementation::Native,
        );
    }

    let mut events = VecDeque::from([
        Some(Event::Paste("local edit".into())),
        None,
        key(KeyCode::Char(':')),
        key(KeyCode::Char('e')),
        key(KeyCode::Char('x')),
        key(KeyCode::Enter),
        key(KeyCode::Char('o')),
        None,
        key(KeyCode::Char('c')),
        None,
        None,
        Some(Event::Resize(80, 24)),
        Some(Event::Paste("new.txt".into())),
        key(KeyCode::Enter),
        None,
        key(KeyCode::Char('j')),
        key(KeyCode::Esc),
        None,
        key(KeyCode::Char(':')),
        Some(Event::Paste("document.use-workspace".into())),
        key(KeyCode::Enter),
    ]);
    let resolve_conflict_at = events.len();
    events.extend([None, None]);
    let mut stream = ScriptedStream::new(
        phase.clone(),
        vec![
            (
                0,
                vec![
                    attached(),
                    snapshot_with_bindings(1, state, registry.binding_catalog()),
                    document_contents(),
                ],
            ),
            (events.len(), vec![ServerMessage::Exited]),
        ],
        None,
    );
    let update = |subscription_id, generation, output, metadata| ServerMessage::Resource {
        update: ResourceUpdate {
            cache: zess_protocol::resource::ResourceCacheUpdate::default(),
            kind: zess_protocol::resource::ResourceUpdateKind::default(),
            subscription_id,
            generation,
            document_scoped: false,
            metadata,
            output,
            document: None,
        },
    };
    let completed = |request_id, server_instance| ServerMessage::CommandResult {
        request_id,
        server_instance,
        result: OperationResult::Completed {
            outcome: CommandOutcome::Applied,
            state_revision: 1,
        },
    };
    let mut pending_edit = None;
    let mut pending_create = None;
    let mut pending_prompt = None;
    let reply_phase = phase.clone();
    stream.reply = Box::new(move |message| match message {
        ClientMessage::Document(DocumentRequest::Edit {
            buffer_id: 7,
            sequence,
            ..
        }) => {
            pending_edit = Some(sequence);
            None
        }
        ClientMessage::Resource {
            request:
                ResourceRequest::Subscribe {
                    subscription_id,
                    input,
                    ..
                },
        } => Some(update(
            subscription_id,
            input.generation,
            PluginOutput {
                display: Some(Display {
                    rows: ["first.txt", "second.txt"]
                        .into_iter()
                        .map(|path| DisplayRow {
                            id: path.into(),
                            text: path.into(),
                            ..Default::default()
                        })
                        .collect(),
                    ..Default::default()
                }),
                selection: Some(ItemSelection {
                    primary: Some("first.txt".into()),
                    selected: vec!["first.txt".into()],
                    anchor: Some("first.txt".into()),
                }),
                ..Default::default()
            },
            Some(PageMetadata {
                item_filter_domain: zess_plugin::ItemFilterDomain::default(),
                cache_policy: zess_plugin::PageCachePolicy::Rows,
                view_id: 20,
                buffer_id: 21,
                options: serde_json::json!({}),
            }),
        )),
        ClientMessage::Command {
            request_id,
            server_instance,
            action:
                CommandAction::Invoke {
                    target:
                        CommandTarget::Page {
                            subscription_id,
                            input,
                        },
                    name,
                    ..
                },
        } if name == "files.create" => {
            pending_create = Some(request_id);
            pending_prompt = Some((subscription_id, input.generation));
            Some(completed(request_id, server_instance))
        }
        ClientMessage::ResultAck { request_id, .. } if pending_create == Some(request_id) => {
            let sequence = pending_edit.take()?;
            let ServerMessage::Document(DocumentEvent::Snapshot(mut current)) = document_contents()
            else {
                unreachable!();
            };
            current.version = 2;
            current.text = "workspace change".into();
            Some(ServerMessage::Document(DocumentEvent::Conflict {
                buffer_id: 7,
                sequence,
                current,
            }))
        }
        ClientMessage::Resize { .. } => {
            // Deliver the minibuffer with the conflict still displayed. Resize does not clear it.
            let (subscription_id, generation) = pending_prompt.take()?;
            Some(update(
                subscription_id,
                generation,
                PluginOutput {
                    requests: vec![HostRequest::MiniBuffer {
                        purpose: "create".into(),
                        text: String::new(),
                        mode: zess_plugin::MiniBufferMode::Text,
                        key_scope: None,
                        confirmation: None,
                    }],
                    ..Default::default()
                },
                None,
            ))
        }
        ClientMessage::Command {
            request_id,
            server_instance,
            action: CommandAction::PagePrompt { .. },
        } => Some(completed(request_id, server_instance)),
        message if exit_target(&message).is_some() => {
            assert!(
                reply_phase.load(Ordering::SeqCst) >= resolve_conflict_at,
                "exit was sent before the user resolved the document conflict"
            );
            None
        }
        _ => None,
    });
    let output = stream.output.clone();
    let mut terminal = ScriptedTerminal {
        phase,
        events,
        wait_at: None,
        output: Vec::new(),
        mouse: false,
    };
    run_connection_with_devices(
        ScriptedFactory(VecDeque::from([stream])),
        &[],
        &mut terminal,
        &mut UnusedClipboard,
    )
    .unwrap();

    let rendered = String::from_utf8_lossy(&terminal.output);
    let (before_typing, _) = rendered
        .split_once("create: new.txt")
        .expect("the page's create prompt did not display the entered name");
    let (_, after_conflict) = before_typing
        .split_once("Document 7 changed in the workspace")
        .expect("the document conflict notice was not displayed");
    assert!(
        after_conflict.contains("create: "),
        "the page's create prompt was hidden until typing began"
    );
    let messages = messages(&output);
    let (submitted, request, subscription) = messages
        .iter()
        .enumerate()
        .find_map(|(index, message)| match message {
            ClientMessage::Command {
                request_id,
                action:
                    CommandAction::PagePrompt {
                        subscription_id,
                        input,
                        purpose,
                        text,
                        cancelled: false,
                        ..
                    },
                ..
            } if purpose == "create" && text == "new.txt" => {
                assert_eq!(input.selection.primary.as_deref(), Some("first.txt"));
                Some((index, *request_id, *subscription_id))
            }
            _ => None,
        })
        .expect("the page's create prompt was not submitted");

    let subsequent_actions = messages[submitted + 1..]
        .iter()
        .filter_map(|message| match message {
            ClientMessage::ResultAck { request_id, .. } if *request_id == request => Some("ack"),
            ClientMessage::Resource {
                request:
                    ResourceRequest::Update {
                        subscription_id,
                        event: ResourceEvent::Select { .. },
                        input,
                    },
            } if *subscription_id == subscription => {
                assert_eq!(input.selection.primary.as_deref(), Some("second.txt"));
                Some("select")
            }
            ClientMessage::Resource {
                request: ResourceRequest::Release { subscription_id },
            } if *subscription_id == subscription => Some("release"),
            message if exit_target(message).is_some() => Some("exit"),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(subsequent_actions, ["ack", "select", "release", "exit"]);
}

#[expect(
    clippy::too_many_lines,
    reason = "Both connections share the stage request ID so the tests can check command order after the replayed completion and its acknowledgment."
)]
fn resume_after_staging(
    command: &str,
    outcome: CommandOutcome,
) -> (Vec<ClientMessage>, Vec<ClientMessage>, RequestId) {
    let phase = Arc::new(Phase::default());
    let state = view_state(
        BufferKind::Data {
            name: "review".into(),
        },
        ViewContent::Items { rows: Vec::new() },
        &["global", "data", "review"],
    );
    let mut registry = Registry::<()>::default();
    registry.register_command(
        "git",
        "",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::Native,
    );
    registry.register_action(
        "git.sidebar",
        "Toggle Git sidebar",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::Native,
    );
    registry.register_action(
        "git.sidebar.stage",
        "",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::BufferEvent {
            kind: "git-sidebar".into(),
            event: "stage".into(),
        },
    );
    registry.register_command(
        "exit",
        "",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::Native,
    );
    for (scope, mode, key, command) in [
        ("global", "normal", "g", "git.sidebar"),
        ("git-sidebar", "normal", "s", "git.sidebar.stage"),
        ("git-sidebar", "normal", "j", "data.move-down"),
        ("global", "normal", ":", "command-prompt"),
        ("global", "prompt", "Enter", "prompt.submit"),
    ] {
        registry.binding(scope, mode, &[key], command);
    }
    for command in ["command-prompt", "prompt.submit", "data.move-down"] {
        registry.register_action(
            command,
            "",
            zess_plugin::CommandScope::Workspace,
            CommandImplementation::Native,
        );
    }
    let bindings = registry.binding_catalog();

    let mut events = VecDeque::from([
        key(KeyCode::Char('g')),
        None,
        None,
        key(KeyCode::Char('s')),
        None,
        key(KeyCode::Char(':')),
        Some(Event::Paste(command.into())),
        key(KeyCode::Enter),
        None,
        None,
    ]);
    if command != "exit" {
        events.extend([
            key(KeyCode::Char('j')),
            None,
            key(KeyCode::Char('s')),
            None,
            None,
        ]);
    }
    let disconnect_at = events.len();
    events.extend([None, None, None, None, None]);
    let mut first = ScriptedStream::new(
        phase.clone(),
        vec![(
            0,
            vec![
                attached(),
                snapshot_with_bindings(1, state.clone(), bindings.clone()),
            ],
        )],
        Some(disconnect_at),
    );
    let snapshot = zess_git::GitWorktreeSnapshot {
        workspace: state.workspace_root.clone().into(),
        worktree: state.workspace_root.clone().into(),
        scan: zess_git::GitStatusRevision::next(),
        entries: ["main.rs", "next.rs"]
            .map(|path| zess_git::GitEntry {
                path: path.into(),
                original_path: None,
                status: zess_git::WorktreeEntryStatus::Untracked,
                line_stats: None,
            })
            .into(),
        path_warning: None,
        line_counts: zess_git::GitLineCountPhase::Complete,
    };
    let mut sidebar = None;
    let stage_request = Arc::new(Mutex::new(None));
    let first_request = stage_request.clone();
    first.reply = Box::new(move |message| match message {
        ClientMessage::Resource {
            request:
                ResourceRequest::Subscribe {
                    subscription_id,
                    source,
                    ..
                },
        } if source.kind.as_str() == "git-sidebar" => {
            sidebar = Some(subscription_id);
            None
        }
        ClientMessage::Resource {
            request:
                ResourceRequest::Update {
                    subscription_id,
                    input,
                    event: ResourceEvent::Resize,
                },
        } if sidebar == Some(subscription_id) => Some(ServerMessage::Resource {
            update: ResourceUpdate {
                cache: zess_protocol::resource::ResourceCacheUpdate::default(),
                kind: zess_protocol::resource::ResourceUpdateKind::default(),
                subscription_id,
                generation: input.generation,
                document_scoped: false,
                output: PluginOutput {
                    display: Some(Display::default()),
                    git_worktree: Some(zess_git::GitWorktreeUpdate::Snapshot(snapshot.clone())),
                    ..Default::default()
                },
                document: None,
                metadata: Some(PageMetadata {
                    item_filter_domain: zess_plugin::ItemFilterDomain::WorkspacePath,
                    cache_policy: zess_plugin::PageCachePolicy::GitSidebar,
                    view_id: 20,
                    buffer_id: 21,
                    options: serde_json::json!({}),
                }),
            },
        }),
        ClientMessage::Command {
            request_id,
            server_instance,
            action:
                CommandAction::Invoke {
                    target: CommandTarget::Page { input, .. },
                    name,
                    ..
                },
        } if name == "git.sidebar.stage" => {
            assert_eq!(input.selection.selected, ["file:main.rs"]);
            assert!(first_request.lock().unwrap().replace(request_id).is_none());
            Some(ServerMessage::CommandResult {
                request_id,
                server_instance,
                result: OperationResult::Pending,
            })
        }
        _ => None,
    });
    let first_output = first.output.clone();

    let mut second = ScriptedStream::new(
        phase.clone(),
        vec![
            (
                disconnect_at,
                vec![attached(), snapshot_with_bindings(2, state, bindings)],
            ),
            (events.len(), vec![ServerMessage::Exited]),
        ],
        None,
    );
    let resumed_request = stage_request.clone();
    second.reply = Box::new(move |message| match message {
        ClientMessage::QueryOperation {
            request_id,
            server_instance,
        } if *resumed_request.lock().unwrap() == Some(request_id) => {
            Some(ServerMessage::CommandResult {
                request_id,
                server_instance,
                result: OperationResult::Completed {
                    outcome: outcome.clone(),
                    state_revision: 2,
                },
            })
        }
        _ => None,
    });
    let second_output = second.output.clone();
    let mut terminal = ScriptedTerminal {
        phase,
        events,
        wait_at: Some(disconnect_at),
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

    let request = stage_request
        .lock()
        .unwrap()
        .expect("the Git page did not submit staging");
    (messages(&first_output), messages(&second_output), request)
}

#[test]
fn exit_waits_for_git_staging_to_complete_across_reconnect() {
    let (first, resumed, request) = resume_after_staging("exit", CommandOutcome::Applied);
    assert!(first.iter().all(|message| exit_target(message).is_none()));
    let actions = resumed
        .iter()
        .filter_map(|message| match message {
            ClientMessage::QueryOperation { request_id, .. } if *request_id == request => {
                Some("query")
            }
            ClientMessage::ResultAck { request_id, .. } if *request_id == request => Some("ack"),
            ClientMessage::Command {
                action: CommandAction::Invoke { name, .. },
                ..
            } if name == "git.sidebar.stage" => Some("stage"),
            message => exit_target(message).map(|target| {
                assert_eq!(
                    *target,
                    CommandTarget::View {
                        view_id: 3,
                        buffer_id: 7
                    }
                );
                "exit"
            }),
        })
        .collect::<Vec<_>>();
    assert_eq!(actions, ["query", "ack", "exit"]);
}

#[test]
fn commits_wait_for_staging_across_reconnect_and_are_cancelled_if_it_fails() {
    for (command, outcome, expected) in [
        ("git commit", CommandOutcome::Applied, Some("commit")),
        (
            "git commit --amend --no-edit",
            CommandOutcome::Applied,
            Some("commit --amend --no-edit"),
        ),
        (
            "git commit --amend",
            CommandOutcome::Failed {
                error: zess_error::ErrorReport::message("staging failed"),
            },
            None,
        ),
    ] {
        let (first, resumed, stage) = resume_after_staging(command, outcome);
        let moved_to_next = first.iter().any(|message| {
            matches!(
                message,
                ClientMessage::Resource {
                    request: ResourceRequest::Update { input, .. }
                } if input.selection.primary.as_deref() == Some("file:next.rs")
            )
        });
        assert_eq!(moved_to_next, command == "git commit --amend --no-edit");
        let staged = first
            .iter()
            .chain(&resumed)
            .filter_map(|message| match message {
                ClientMessage::Command {
                    action:
                        CommandAction::Invoke {
                            name,
                            target: CommandTarget::Page { input, .. },
                            ..
                        },
                    ..
                } if name == "git.sidebar.stage" => input.selection.primary.as_deref(),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(staged, ["file:main.rs"]);
        let submitted = |messages: &[ClientMessage]| {
            messages
                .iter()
                .filter_map(|message| match message {
                    ClientMessage::Command {
                        action:
                            CommandAction::Request {
                                request: HostRequest::Action { name, argument },
                                ..
                            },
                        ..
                    } if name == "git" => Some(argument["argument"].as_str().unwrap().to_owned()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert!(submitted(&first).is_empty());
        let ack = resumed.iter().position(|message| {
            matches!(message, ClientMessage::ResultAck { request_id, .. } if *request_id == stage)
        }).unwrap();
        assert!(submitted(&resumed[..ack]).is_empty());
        assert_eq!(
            submitted(&resumed[ack + 1..]),
            expected.into_iter().collect::<Vec<_>>()
        );
    }
}
