use super::*;
use zess_protocol::{
    CODE_ACTION_COMMAND, CODE_ACTION_KEY_SCOPE, CodeActionItem, CodeActionMenu, CodeActionMenuId,
    CodeActionRequest, CodeActionRequestId, ProjectDocumentEdit, ProjectTransaction,
    ProjectTransactionId, workspace_view::LayerContent,
};

fn session() -> ServerMessage {
    let mut state = view_state(
        BufferKind::Text {
            path: Some("src/main.rs".into()),
        },
        ViewContent::Text { lines: Vec::new() },
        &["global", "text"],
    );
    state.buffers[0].language.code_action = true;
    state.buffers[0].language.format = true;
    let mut registry = Registry::<()>::default();
    for (scope, mode, keys, command) in [
        ("text", "normal", &["i"][..], "insert"),
        ("text", "insert", &["Esc"], "escape"),
        ("text", "normal", &[":"], "command-prompt"),
        ("text", "normal", &["%"], "select-all"),
        ("text", "normal", &["f"], "flip-selections"),
        (
            zess_protocol::FORMAT_KEY_SCOPE,
            "normal",
            &["space", "f"],
            zess_protocol::FORMAT_COMMAND,
        ),
        (
            CODE_ACTION_KEY_SCOPE,
            "normal",
            &["space", "a"],
            CODE_ACTION_COMMAND,
        ),
        ("global", "prompt", &["?"], "help"),
        ("help", "normal", &["q"], "help.close"),
        ("global", "normal", &["space", "/"], "workspace.search.open"),
        ("global", "prompt", &["Down"], "prompt.complete-down"),
        ("global", "prompt", &["Enter"], "prompt.submit"),
        ("global", "prompt", &["Esc"], "prompt.cancel"),
    ] {
        registry.register_action(
            command,
            "",
            zess_plugin::CommandScope::focused(&[scope]),
            CommandImplementation::Native,
        );
        registry.binding(scope, mode, keys, command);
    }
    registry.register_action(
        "commit",
        "",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::Request(zess_plugin::HostRequest::Action {
            name: "git".into(),
            argument: serde_json::json!({"argument": "commit"}),
        }),
    );
    registry.binding("global", "normal", &["c"], "commit");
    registry.register_command_line(CODE_ACTION_COMMAND, CODE_ACTION_COMMAND);
    registry.register_command_line("insert", "insert");
    snapshot_with_bindings(1, state, registry.binding_catalog())
}

fn menu(id: u64) -> ServerMessage {
    ServerMessage::CodeActions {
        id: CodeActionRequestId(id),
        result: Ok(CodeActionMenu {
            menu: CodeActionMenuId(19),
            items: [("Rename", "refactor"), ("Replace call", "refactor.inline")]
                .map(|(title, kind)| CodeActionItem {
                    title: title.into(),
                    kind: Some(kind.into()),
                    server: "test".into(),
                    preferred: false,
                })
                .into(),
        }),
    }
}

fn source() -> DocumentSnapshot {
    let ServerMessage::Document(DocumentEvent::Snapshot(mut source)) = document_contents() else {
        unreachable!()
    };
    source.text = "aβc".into();
    source.path = Some("src/main.rs".into());
    source
}

fn run(
    batches: Vec<(usize, Vec<ServerMessage>)>,
    events: VecDeque<Option<Event>>,
) -> Vec<ClientMessage> {
    run_in(initial(), batches, events, None)
}

fn initial() -> Vec<ServerMessage> {
    vec![
        attached(),
        session(),
        ServerMessage::Document(DocumentEvent::Snapshot(source())),
    ]
}

fn run_in(
    initial: Vec<ServerMessage>,
    batches: Vec<(usize, Vec<ServerMessage>)>,
    events: VecDeque<Option<Event>>,
    wait_at: Option<usize>,
) -> Vec<ClientMessage> {
    exchange(initial, batches, events, wait_at).0
}

fn exchange(
    initial: Vec<ServerMessage>,
    mut batches: Vec<(usize, Vec<ServerMessage>)>,
    events: VecDeque<Option<Event>>,
    wait_at: Option<usize>,
) -> (Vec<ClientMessage>, String) {
    let phase = Arc::new(Phase::default());
    batches.insert(0, (0, initial));
    batches.push((events.len() - 1, vec![ServerMessage::Exited]));
    let mut stream = ScriptedStream::new(phase.clone(), batches, None);
    stream.reply = Box::new(|message| match message {
        ClientMessage::Document(DocumentRequest::History {
            buffer_id,
            sequence,
            base_version,
            ..
        }) => Some(ServerMessage::Document(DocumentEvent::Applied {
            buffer_id,
            sequence,
            version: base_version,
            modified: true,
        })),
        _ => None,
    });
    let sent = stream.output.clone();
    let mut terminal = ScriptedTerminal {
        phase,
        events,
        wait_at,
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
    (messages(&sent), String::from_utf8(terminal.output).unwrap())
}

fn queries(sent: &[ClientMessage]) -> Vec<&CodeActionRequest> {
    sent.iter()
        .filter_map(|message| match message {
            ClientMessage::CodeActions { request } => Some(request),
            _ => None,
        })
        .collect()
}

fn actions(sent: &[ClientMessage]) -> Vec<&CommandAction> {
    sent.iter()
        .filter_map(|message| match message {
            ClientMessage::Command { action, .. } => Some(action),
            _ => None,
        })
        .collect()
}

fn edits(sent: &[ClientMessage]) -> Vec<(u64, &str)> {
    sent.iter()
        .filter_map(|message| {
            let ClientMessage::Document(DocumentRequest::Edit {
                base_version,
                changes,
                ..
            }) = message
            else {
                return None;
            };
            let [change] = changes.as_slice() else {
                panic!("each typed character should produce one edit")
            };
            Some((*base_version, change.insert.as_str()))
        })
        .collect()
}

#[test]
fn formatting_waits_for_the_edited_version_and_blocks_input_until_the_result() {
    let mut updated = source();
    updated.version = 3;
    updated.text = "formatted".into();
    updated.modified = true;
    let sent = run(
        vec![
            (
                6,
                vec![ServerMessage::Document(DocumentEvent::Applied {
                    buffer_id: 7,
                    sequence: 1,
                    version: 2,
                    modified: true,
                })],
            ),
            (
                10,
                vec![
                    ServerMessage::Document(DocumentEvent::Snapshot(updated)),
                    completed(
                        1,
                        CommandOutcome::ProjectEdited {
                            transaction: ProjectTransaction {
                                id: ProjectTransactionId(42),
                                title: "Format".into(),
                                documents: vec![ProjectDocumentEdit {
                                    buffer_id: 7,
                                    version: 3,
                                    modified_before_edit: true,
                                    ranges: std::iter::once(0..9).collect(),
                                }],
                            },
                            error: None,
                        },
                    ),
                ],
            ),
        ],
        VecDeque::from([
            key(KeyCode::Char('i')),
            key(KeyCode::Char('A')),
            key(KeyCode::Esc),
            key(KeyCode::Char(' ')),
            key(KeyCode::Char('f')),
            key(KeyCode::Char('i')),
            key(KeyCode::Char('B')),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ]),
    );
    assert!(matches!(
        actions(&sent).as_slice(),
        [CommandAction::FormatDocument {
            buffer_id: 7,
            version: 2
        }]
    ));
    assert_eq!(edits(&sent), [(1, "A"), (3, "B")]);
}

#[test]
fn code_actions_follow_earlier_edits_and_later_input_uses_the_applied_document() {
    let ServerMessage::Document(DocumentEvent::Snapshot(mut updated)) = document_contents() else {
        unreachable!()
    };
    updated.version = 3;
    updated.text = "updated".into();
    let sent = run(
        vec![
            (
                6,
                vec![ServerMessage::Document(DocumentEvent::Applied {
                    buffer_id: 7,
                    sequence: 1,
                    version: 2,
                    modified: true,
                })],
            ),
            (10, vec![menu(1)]),
            (
                16,
                vec![
                    ServerMessage::Document(DocumentEvent::Snapshot(updated)),
                    completed(1, CommandOutcome::Applied),
                ],
            ),
        ],
        VecDeque::from([
            key(KeyCode::Char('i')),
            key(KeyCode::Char('A')),
            key(KeyCode::Esc),
            key(KeyCode::Char(' ')),
            key(KeyCode::Char('a')),
            None,
            None,
            None,
            None,
            None,
            Some(Event::Paste("inline".into())),
            key(KeyCode::Enter),
            key(KeyCode::Char('i')),
            key(KeyCode::Char('B')),
            None,
            None,
            None,
            None,
            None,
            None,
        ]),
    );
    assert!(matches!(
        queries(&sent).as_slice(),
        [CodeActionRequest {
            buffer_id: 7,
            version: 2,
            ..
        }]
    ));
    let actions = actions(&sent);
    assert!(
        matches!(
            actions.as_slice(),
            [CommandAction::ApplyCodeAction {
                menu: CodeActionMenuId(19),
                index: 1
            },]
        ),
        "{actions:?}"
    );
    assert_eq!(edits(&sent), [(1, "A"), (3, "B")]);
    assert!(
        !sent
            .iter()
            .any(|message| matches!(message, ClientMessage::DismissCodeActions { .. }))
    );
}

#[test]
fn a_late_code_action_menu_does_not_intercept_insert_input() {
    let sent = run(
        vec![(4, vec![menu(1)])],
        VecDeque::from([
            key(KeyCode::Char(' ')),
            key(KeyCode::Char('a')),
            key(KeyCode::Char('i')),
            None,
            key(KeyCode::Char('x')),
            None,
            None,
            None,
        ]),
    );
    assert!(sent.iter().any(|message| matches!(
        message,
        ClientMessage::CancelCodeActions {
            id: CodeActionRequestId(1)
        }
    )));
    assert_eq!(edits(&sent), [(1, "x")]);
    assert!(sent.iter().any(|message| matches!(
        message,
        ClientMessage::DismissCodeActions {
            menu: CodeActionMenuId(19)
        }
    )));
}

#[test]
fn cancelling_a_code_action_for_a_reversed_selection_leaves_the_document_editable() {
    let sent = run(
        vec![(7, vec![menu(1)])],
        VecDeque::from([
            key(KeyCode::Char('%')),
            key(KeyCode::Char('f')),
            key(KeyCode::Char(':')),
            Some(Event::Paste(CODE_ACTION_COMMAND.into())),
            key(KeyCode::Enter),
            None,
            None,
            key(KeyCode::Esc),
            key(KeyCode::Char('i')),
            key(KeyCode::Char('x')),
            None,
            None,
            None,
        ]),
    );
    let queries = queries(&sent);
    assert!(
        matches!(
            queries.as_slice(),
            [CodeActionRequest {
                range: zess_protocol::TextRange { anchor: 0, head: 3 },
                ..
            },]
        ),
        "{queries:?}"
    );
    assert_eq!(edits(&sent), [(1, "x")]);
    assert!(sent.iter().any(|message| matches!(
        message,
        ClientMessage::DismissCodeActions {
            menu: CodeActionMenuId(19)
        }
    )));
}

fn click(column: u16) -> [Option<Event>; 2] {
    click_at(column, 0)
}

fn click_at(column: u16, row: u16) -> [Option<Event>; 2] {
    [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ]
    .map(|kind| {
        Some(Event::Mouse(crossterm::event::MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }))
    })
}

#[test]
fn deferred_clicks_respect_the_original_timing_and_intervening_mouse_events() {
    for interrupt in [
        None,
        Some((MouseEventKind::Down(MouseButton::Right), 9)),
        Some((MouseEventKind::Moved, 10)),
        Some((MouseEventKind::Moved, 9)),
    ] {
        let mut snapshot = session();
        let ServerMessage::Snapshot { state, .. } = &mut snapshot else {
            unreachable!()
        };
        state.views[0].options =
            Some(serde_json::json!({"double-click-command":CODE_ACTION_COMMAND}));
        let mut doc = source();
        doc.text = "a long line of code".into();
        let mut events = VecDeque::from([
            key(KeyCode::Char(' ')),
            key(KeyCode::Char('a')),
            None,
            None,
            key(KeyCode::Enter),
        ]);
        events.extend(click(9));
        let pause = interrupt.is_none().then_some(events.len());
        if let Some((kind, column)) = interrupt {
            events.push_back(Some(Event::Mouse(crossterm::event::MouseEvent {
                kind,
                column,
                row: 0,
                modifiers: KeyModifiers::NONE,
            })));
        }
        events.extend(click(9));
        events.extend([key(KeyCode::Char('i')), key(KeyCode::Char('x'))]);
        events.resize(16, None);
        let sent = run_in(
            vec![
                attached(),
                snapshot,
                ServerMessage::Document(DocumentEvent::Snapshot(doc)),
            ],
            vec![
                (4, vec![menu(1)]),
                (13, vec![completed(1, CommandOutcome::Applied)]),
            ],
            events,
            pause,
        );
        let actions = actions(&sent);
        let [CommandAction::ApplyCodeAction { .. }] = actions.as_slice() else {
            panic!("the click sequence must follow a submitted edit: {actions:?}");
        };
        let queries = queries(&sent);
        if interrupt == Some((MouseEventKind::Moved, 9)) {
            // A move within the clicked cell preserves the double click.
            assert_eq!(queries.len(), 2, "{queries:?}");
        } else {
            assert_eq!(queries.len(), 1, "{interrupt:?}: {queries:?}");
        }
        assert_eq!(edits(&sent), [(1, "x")], "{interrupt:?}");
    }
}

#[test]
fn help_preserves_the_selected_code_action_until_confirmation() {
    let sent = run(
        vec![(4, vec![menu(1)])],
        VecDeque::from([
            key(KeyCode::Char(' ')),
            key(KeyCode::Char('a')),
            None,
            None,
            key(KeyCode::Down),
            key(KeyCode::Char('?')),
            key(KeyCode::Down),
            key(KeyCode::Char('q')),
            key(KeyCode::Enter),
            None,
            None,
            None,
        ]),
    );
    assert!(matches!(
        actions(&sent).as_slice(),
        [CommandAction::ApplyCodeAction {
            menu: CodeActionMenuId(19),
            index: 1
        }]
    ));
    assert!(
        !sent
            .iter()
            .any(|message| matches!(message, ClientMessage::DismissCodeActions { .. }))
    );
}

#[test]
fn a_resize_after_a_deferred_click_preserves_the_clicked_pane_for_the_following_edit() {
    use zess_protocol::workspace_view::{Axis, DocumentPanes, WorkspaceView};
    let mut panes = DocumentPanes::new(3, 7);
    let (left, right) = panes.split(Axis::Vertical);
    panes.set_buffer(right.view_id, 8);
    panes.focus(left.view_id);
    let mut other = source();
    other.buffer_id = 8;
    other.path = Some("src/lib.rs".into());
    let mut snapshot = session();
    let ServerMessage::Snapshot { state, .. } = &mut snapshot else {
        unreachable!()
    };
    state.workspace.buffers.push(8);
    state.buffers.push(BufferSummary {
        id: 8,
        kind: BufferKind::Text {
            path: other.path.clone(),
        },
        ..state.buffers[0].clone()
    });
    let initial = vec![
        ServerMessage::Attached {
            server_instance: ServerInstanceId("server".into()),
            context_epoch: 5,
            workspace_view: Some(WorkspaceView {
                text_panes: Some(panes),
                ..Default::default()
            }),
            documents: vec![source(), other],
        },
        snapshot,
    ];
    let [press, release] = click(46);
    let sent = run_in(
        initial,
        vec![
            (4, vec![menu(1)]),
            (12, vec![completed(1, CommandOutcome::Applied)]),
        ],
        VecDeque::from([
            key(KeyCode::Char(' ')),
            key(KeyCode::Char('a')),
            None,
            None,
            key(KeyCode::Enter),
            press,
            release,
            key(KeyCode::Char('i')),
            key(KeyCode::Char('x')),
            Some(Event::Resize(120, 24)),
            None,
            None,
            None,
            None,
            None,
        ]),
        None,
    );
    assert!(matches!(
        queries(&sent).as_slice(),
        [CodeActionRequest { buffer_id: 7, .. }]
    ));
    assert!(matches!(
        actions(&sent).as_slice(),
        [CommandAction::ApplyCodeAction { .. }]
    ));
    assert_eq!(edits(&sent), [(1, "x")]);
    assert!(sent.iter().any(|message| matches!(
        message,
        ClientMessage::Document(DocumentRequest::Edit { buffer_id: 8, .. })
    )));
    assert!(sent.iter().any(|message| matches!(
        message,
        ClientMessage::Resize {
            width: 120,
            height: 24
        }
    )));
}

#[test]
fn changing_the_path_without_editing_invalidates_pending_visible_and_suspended_action_menus() {
    for (phase, suspended) in [(3, false), (6, false), (6, true)] {
        let mut renamed = source();
        renamed.path = Some("src/renamed.rs".into());
        let mut batches = vec![
            (4, vec![menu(1)]),
            (
                phase,
                vec![ServerMessage::Document(DocumentEvent::Snapshot(renamed))],
            ),
        ];
        batches.sort_by_key(|(phase, _)| *phase);
        let sent = run(
            batches,
            VecDeque::from([
                key(KeyCode::Char(' ')),
                key(KeyCode::Char('a')),
                None,
                None,
                if suspended {
                    key(KeyCode::Char('?'))
                } else {
                    None
                },
                None,
                None,
                if suspended {
                    key(KeyCode::Char('q'))
                } else {
                    None
                },
                key(KeyCode::Char('i')),
                key(KeyCode::Char('x')),
                None,
                None,
                None,
            ]),
        );
        assert_eq!(queries(&sent).len(), 1);
        assert!(actions(&sent).is_empty());
        assert_eq!(edits(&sent), [(1, "x")]);
        assert!(sent.iter().any(|message| matches!(
            message,
            ClientMessage::DismissCodeActions {
                menu: CodeActionMenuId(19)
            }
        )));
    }
}

#[test]
fn a_commit_started_during_replay_receives_the_remaining_input() {
    let ServerMessage::Snapshot {
        mut state,
        bindings,
        ..
    } = session()
    else {
        unreachable!()
    };
    let mut message = source();
    message.buffer_id = 8;
    message.path = Some(".git/COMMIT_EDITMSG".into());
    state.buffers.push(BufferSummary {
        id: 8,
        kind: BufferKind::Text {
            path: message.path.clone(),
        },
        language: zess_protocol::LanguageCapabilities::default(),
        ..state.buffers[0].clone()
    });
    state.client_actions.push(zess_protocol::ClientAction {
        id: 9,
        kind: zess_protocol::ClientActionKind::OpenFileLayer { buffer_id: 8 },
    });
    let mut events = VecDeque::from([
        key(KeyCode::Char(' ')),
        key(KeyCode::Char('a')),
        None,
        None,
        key(KeyCode::Enter),
        key(KeyCode::Char('c')),
        key(KeyCode::Char('i')),
        key(KeyCode::Char('X')),
    ]);
    events.resize(17, None);
    let sent = run(
        vec![
            (4, vec![menu(1)]),
            (9, vec![completed(1, CommandOutcome::Applied)]),
            (
                11,
                vec![
                    ServerMessage::CommandResult {
                        request_id: RequestId(2),
                        server_instance: ServerInstanceId("server".into()),
                        result: OperationResult::Pending,
                    },
                    snapshot_with_bindings(2, state, bindings),
                ],
            ),
            (
                13,
                vec![ServerMessage::Document(DocumentEvent::Snapshot(message))],
            ),
        ],
        events,
    );
    assert_eq!(edits(&sent), [(1, "X")]);
    assert!(sent.iter().any(|message| matches!(
        message,
        ClientMessage::Document(DocumentRequest::Edit { buffer_id: 8, .. })
    )));
}

fn reconnected_stream(phase: Arc<Phase>, submitted: bool) -> ScriptedStream {
    let mut restored = source();
    if submitted {
        restored.version = 2;
        restored.text = "updated".into();
    }
    ScriptedStream::new(
        phase,
        vec![
            (
                9,
                vec![
                    attached(),
                    session(),
                    ServerMessage::Document(DocumentEvent::Snapshot(restored)),
                ],
            ),
            (
                10,
                vec![if submitted {
                    completed(1, CommandOutcome::Applied)
                } else {
                    menu(1)
                }],
            ),
            (16, vec![ServerMessage::Exited]),
        ],
        None,
    )
}

#[test]
fn reconnect_expires_menu_queries_and_open_menus_but_recovers_submitted_edits() {
    for (opened, submitted) in [(false, false), (true, false), (true, true)] {
        let phase = Arc::new(Phase::default());
        let mut batches = vec![(0, initial())];
        if opened {
            batches.push((4, vec![menu(1)]));
        }
        let first = ScriptedStream::new(phase.clone(), batches, Some(8));
        let second = reconnected_stream(phase.clone(), submitted);
        let output = second.output.clone();
        let mut events =
            VecDeque::from([key(KeyCode::Char(' ')), key(KeyCode::Char('a')), None, None]);
        if submitted {
            events.extend([
                key(KeyCode::Enter),
                key(KeyCode::Char('i')),
                key(KeyCode::Char('X')),
            ]);
        } else {
            if opened {
                events.push_back(key(KeyCode::Char('?')));
            }
            events.resize(11, None);
            if opened {
                events.push_back(key(KeyCode::Char('q')));
            }
            events.extend([key(KeyCode::Char('i')), key(KeyCode::Char('X'))]);
        }
        events.resize(17, None);
        let mut terminal = ScriptedTerminal {
            phase,
            events,
            wait_at: Some(8),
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
        let sent = messages(&output);
        assert_eq!(
            sent.iter().any(|message| matches!(
                message,
                ClientMessage::ResultAck {
                    request_id: RequestId(1),
                    ..
                }
            )),
            submitted
        );
        assert_eq!(
            sent.iter().any(|message| matches!(
                message,
                ClientMessage::QueryOperation {
                    request_id: RequestId(1),
                    ..
                }
            )),
            submitted
        );
        if !submitted {
            assert!(sent.iter().any(|message| matches!(
                message,
                ClientMessage::DismissCodeActions {
                    menu: CodeActionMenuId(19)
                }
            )));
        }
        assert!(actions(&sent).is_empty());
        assert_eq!(
            edits(&sent),
            [(if submitted { 2 } else { 1 }, "X")],
            "opened={opened} submitted={submitted}"
        );
    }
}

#[test]
fn the_picker_labels_standard_action_kinds_and_preserves_provider_extensions() {
    let items = [
        ("Repair", Some("quickfix")),
        ("Rename", Some("refactor")),
        ("Create function", Some("refactor.extract")),
        ("Replace call", Some("refactor.inline")),
        ("Convert", Some("refactor.rewrite")),
        ("Update", Some("source")),
        ("Sort", Some("source.organizeImports")),
        ("Correct", Some("source.fixAll")),
        ("Custom", Some("refactor.vendor.convert")),
        ("Run command", None),
    ]
    .map(|(title, kind)| CodeActionItem {
        title: title.into(),
        kind: kind.map(str::to_owned),
        server: "test".into(),
        preferred: false,
    });
    let response = ServerMessage::CodeActions {
        id: CodeActionRequestId(1),
        result: Ok(CodeActionMenu {
            menu: CodeActionMenuId(19),
            items: items.into(),
        }),
    };
    let (_, output) = exchange(
        initial(),
        vec![(4, vec![response])],
        VecDeque::from([
            key(KeyCode::Char(' ')),
            key(KeyCode::Char('a')),
            None,
            None,
            None,
            None,
        ]),
        None,
    );
    for label in [
        "Repair · Quick fix",
        "Rename · Refactor",
        "Create function · Extract",
        "Replace call · Inline",
        "Convert · Rewrite",
        "Update · Source",
        "Sort · Organize imports",
        "Correct · Fix all",
        "Custom · refactor.vendor.convert",
        "Run command",
    ] {
        assert!(output.contains(label), "{label}");
    }
    assert!(!output.contains("Run command ·"));
}

#[test]
fn a_prefetched_menu_survives_the_command_prompt_and_filters_by_the_original_index() {
    let mut events = VecDeque::from([None, None, None, key(KeyCode::Char('%'))]);
    events.resize(26, None);
    events.extend([
        key(KeyCode::Char(':')),
        Some(Event::Paste(CODE_ACTION_COMMAND.into())),
        key(KeyCode::Enter),
        Some(Event::Paste("inline".into())),
        key(KeyCode::Enter),
        None,
        None,
    ]);
    let (sent, output) = exchange(initial(), vec![(24, vec![menu(1)])], events, None);
    assert!(matches!(
        queries(&sent).as_slice(),
        [CodeActionRequest {
            range: zess_protocol::TextRange { anchor: 0, head: 3 },
            ..
        }]
    ));
    assert!(matches!(
        actions(&sent).as_slice(),
        [CommandAction::ApplyCodeAction {
            menu: CodeActionMenuId(19),
            index: 1
        }]
    ));
    assert!(!output.contains("Loading code actions"));
}

#[test]
fn repeated_invocation_joins_the_prefetch_and_escape_cancels_the_wait() {
    let mut events = VecDeque::new();
    events.resize(20, None);
    events.extend([
        key(KeyCode::Char(' ')),
        key(KeyCode::Char('a')),
        key(KeyCode::Char(' ')),
        key(KeyCode::Char('a')),
    ]);
    events.resize(42, None);
    events.push_back(key(KeyCode::Esc));
    events.resize(64, None);
    events.extend([key(KeyCode::Char('i')), key(KeyCode::Char('x')), None, None]);
    let (sent, output) = exchange(initial(), vec![(46, vec![menu(1)])], events, None);
    assert_eq!(queries(&sent).len(), 1);
    assert_eq!(output.matches("Loading code actions").count(), 1);
    assert!(sent.iter().any(|message| matches!(
        message,
        ClientMessage::CancelCodeActions {
            id: CodeActionRequestId(1)
        }
    )));
    assert!(sent.iter().any(|message| matches!(
        message,
        ClientMessage::DismissCodeActions {
            menu: CodeActionMenuId(19)
        }
    )));
    assert_eq!(edits(&sent), [(1, "x")]);
}

#[test]
fn refreshing_a_waiting_query_releases_the_late_menu_and_only_opens_its_replacement() {
    let ServerMessage::CodeActions {
        id,
        result: Ok(mut replacement),
    } = menu(2)
    else {
        unreachable!()
    };
    replacement.menu = CodeActionMenuId(20);
    let sent = run(
        vec![
            (3, vec![ServerMessage::RefreshCodeActions { buffer_id: 7 }]),
            (4, vec![menu(1)]),
            (
                6,
                vec![ServerMessage::CodeActions {
                    id,
                    result: Ok(replacement),
                }],
            ),
        ],
        VecDeque::from([
            key(KeyCode::Char(' ')),
            key(KeyCode::Char('a')),
            None,
            None,
            key(KeyCode::Enter),
            None,
            key(KeyCode::Char(' ')),
            key(KeyCode::Char('a')),
            key(KeyCode::Enter),
            None,
            None,
        ]),
    );
    assert_eq!(queries(&sent).len(), 2);
    assert!(sent.iter().any(|message| matches!(
        message,
        ClientMessage::CancelCodeActions {
            id: CodeActionRequestId(1)
        }
    )));
    assert!(sent.iter().any(|message| matches!(
        message,
        ClientMessage::DismissCodeActions {
            menu: CodeActionMenuId(19)
        }
    )));
    assert!(matches!(
        actions(&sent).as_slice(),
        [CommandAction::ApplyCodeAction {
            menu: CodeActionMenuId(20),
            index: 0
        }]
    ));
}

#[test]
fn empty_and_failed_prefetches_do_not_poll_or_take_focus() {
    for result in [
        Ok(CodeActionMenu {
            menu: CodeActionMenuId(19),
            items: Vec::new(),
        }),
        Err(zess_error::ErrorReport::message("provider unavailable")),
    ] {
        let mut events = VecDeque::new();
        events.resize(43, None);
        events.extend([key(KeyCode::Char('i')), key(KeyCode::Char('x')), None, None]);
        let (sent, output) = exchange(
            initial(),
            vec![(
                20,
                vec![ServerMessage::CodeActions {
                    id: CodeActionRequestId(1),
                    result,
                }],
            )],
            events,
            None,
        );
        assert_eq!(queries(&sent).len(), 1);
        assert_eq!(edits(&sent), [(1, "x")]);
        assert!(!output.contains("Loading code actions"));
        assert!(!output.contains("No code actions available"));
    }
}

fn transaction() -> ProjectTransaction {
    ProjectTransaction {
        id: ProjectTransactionId(42),
        title: "Rename".into(),
        documents: [8, 7]
            .map(|buffer_id| ProjectDocumentEdit {
                buffer_id,
                version: 1,
                modified_before_edit: false,
                ranges: std::iter::once(0..2).collect(),
            })
            .into(),
    }
}

#[test]
fn a_partial_failure_preserves_the_provider_error_even_when_the_results_open_in_the_background() {
    let ServerMessage::Snapshot { state, .. } = session() else {
        unreachable!()
    };
    let mut workbench = crate::workbench::Workbench::default();
    workbench.synchronize(&state);
    let error = zess_error::ErrorReport::message("follow-up failed");
    let effects = workbench.code_action_applied(transaction(), Some(error.clone()), &state, false);
    let [crate::workbench::Effect::Error(report)] = effects.as_slice() else {
        panic!("the background notice should accompany the failure");
    };
    assert_eq!(report.source.as_deref(), Some(&error));
}

fn project_workspace() -> (Vec<ServerMessage>, DocumentSnapshot) {
    let mut snapshot = session();
    let ServerMessage::Snapshot { state, .. } = &mut snapshot else {
        unreachable!()
    };
    let mut other = source();
    other.buffer_id = 8;
    other.path = Some("src/lib.rs".into());
    state.buffers.push(BufferSummary {
        id: 8,
        kind: BufferKind::Text {
            path: other.path.clone(),
        },
        ..state.buffers[0].clone()
    });
    state.workspace.buffers.push(8);
    (
        vec![
            attached(),
            snapshot,
            ServerMessage::Document(DocumentEvent::Snapshot(source())),
        ],
        other,
    )
}

#[test]
fn a_partial_project_edit_opens_once_behind_queued_input_and_is_saved_before_acknowledgment() {
    let (initial, other) = project_workspace();
    let transaction = transaction();
    let outcome = || {
        completed(
            1,
            CommandOutcome::ProjectEdited {
                transaction: transaction.clone(),
                error: Some(zess_error::ErrorReport::message("follow-up failed")),
            },
        )
    };
    let mut events = VecDeque::from([
        key(KeyCode::Char(' ')),
        key(KeyCode::Char('a')),
        None,
        None,
        key(KeyCode::Enter),
        key(KeyCode::Char('i')),
        key(KeyCode::Char('X')),
    ]);
    events.resize(33, None);
    let sent = run_in(
        initial,
        vec![
            (4, vec![menu(1)]),
            (24, vec![outcome(), outcome()]),
            (
                26,
                vec![ServerMessage::Document(DocumentEvent::Snapshot(other))],
            ),
            (
                28,
                vec![ServerMessage::Document(DocumentEvent::Applied {
                    buffer_id: 7,
                    sequence: 1,
                    version: 2,
                    modified: true,
                })],
            ),
        ],
        events,
        None,
    );
    assert_eq!(queries(&sent).len(), 1);
    assert!(matches!(
        actions(&sent).as_slice(),
        [CommandAction::ApplyCodeAction {
            menu: CodeActionMenuId(19),
            index: 0
        }]
    ));
    assert_eq!(edits(&sent), [(1, "X")]);
    assert!(sent.iter().any(|message| matches!(
        message,
        ClientMessage::Document(DocumentRequest::Edit { buffer_id: 7, .. })
    )));
    let saved = sent.iter().position(|message| {
        let ClientMessage::SaveWorkspaceView { view } = message else {
            return false;
        };
        view.stacks.values().any(|layers| {
            let [edits, document] = layers.as_slice() else {
                return false;
            };
            matches!(&edits.content, LayerContent::ProjectEdits { transaction: saved, .. } if saved.id == transaction.id)
                && matches!(document.content, LayerContent::Document { buffer_id: 7, .. })
        })
    }).expect("the transaction should be saved under the original document");
    let ack = sent
        .iter()
        .position(|message| {
            matches!(
                message,
                ClientMessage::ResultAck {
                    request_id: RequestId(1),
                    ..
                }
            )
        })
        .expect("the completed project edit should be acknowledged");
    assert!(saved < ack);
}

#[test]
fn an_error_overlay_blocks_only_the_picker_rows_it_covers() {
    struct ShortTerminal(ScriptedTerminal);

    impl TerminalIo for ShortTerminal {
        type Writer = Vec<u8>;

        fn writer(&mut self) -> &mut Self::Writer {
            self.0.writer()
        }

        fn size(&self) -> Result<(u16, u16)> {
            Ok((80, 4))
        }

        fn poll_event(&mut self, timeout: Duration) -> Result<Option<Event>> {
            self.0.poll_event(timeout)
        }

        fn mouse_capture(&self) -> bool {
            self.0.mouse_capture()
        }

        fn set_mouse_capture(&mut self, enabled: bool) -> Result<()> {
            self.0.set_mouse_capture(enabled)
        }
    }

    let mut update = session();
    let ServerMessage::Snapshot {
        state,
        state_revision,
        ..
    } = &mut update
    else {
        unreachable!()
    };
    *state_revision = 2;
    state
        .status
        .errors
        .push(zess_error::ErrorReport::message("error"));
    let phase = Arc::new(Phase::default());
    let stream = ScriptedStream::new(
        phase.clone(),
        vec![
            (0, initial()),
            (4, vec![menu(1)]),
            (5, vec![update]),
            (15, vec![ServerMessage::Exited]),
        ],
        None,
    );
    let output = stream.output.clone();
    let mut events = VecDeque::from([
        key(KeyCode::Char(' ')),
        key(KeyCode::Char('a')),
        None,
        None,
        None,
    ]);
    for row in [2, 2, 1, 1] {
        events.extend(click_at(1, row));
    }
    events.resize(16, None);
    let mut terminal = ShortTerminal(ScriptedTerminal {
        phase,
        events,
        wait_at: None,
        output: Vec::new(),
        mouse: false,
    });
    run_connection_with_devices(
        ScriptedFactory(VecDeque::from([stream])),
        &[],
        &mut terminal,
        &mut UnusedClipboard,
    )
    .unwrap();
    assert!(matches!(
        actions(&messages(&output)).as_slice(),
        [CommandAction::ApplyCodeAction {
            menu: CodeActionMenuId(19),
            index: 0
        }]
    ));
}

#[test]
fn a_double_click_release_or_resize_keeps_the_project_results_in_front() {
    for double_click in [true, false] {
        let (initial, other) = project_workspace();
        let mut events =
            VecDeque::from([key(KeyCode::Char(' ')), key(KeyCode::Char('a')), None, None]);
        if double_click {
            events.extend(click_at(1, 1));
            events.extend(click_at(1, 1));
        } else {
            events.extend([key(KeyCode::Enter), Some(Event::Resize(80, 22))]);
        }
        events.resize(17, None);
        let sent = run_in(
            initial,
            vec![
                (4, vec![menu(1)]),
                (
                    10,
                    vec![completed(
                        1,
                        CommandOutcome::ProjectEdited {
                            transaction: transaction(),
                            error: None,
                        },
                    )],
                ),
                (
                    12,
                    vec![ServerMessage::Document(DocumentEvent::Snapshot(other))],
                ),
            ],
            events,
            None,
        );
        assert!(sent.iter().any(|message| {
            let ClientMessage::SaveWorkspaceView {view} = message else {
                return false;
            };
            view.stacks.values().any(|layers| {
                matches!(layers.last().map(|layer| &layer.content), Some(LayerContent::ProjectEdits {transaction, ..}) if transaction.id == ProjectTransactionId(42))
            })
        }), "double_click={double_click}");
        if !double_click {
            assert!(sent.iter().any(|message| matches!(
                message,
                ClientMessage::Resize {
                    width: 80,
                    height: 22
                }
            )));
        }
    }
}

#[test]
fn resynchronization_allows_escape_and_preserves_new_command_input_against_a_late_menu() {
    for escape in [true, false] {
        let ServerMessage::Snapshot {
            state, bindings, ..
        } = session()
        else {
            unreachable!()
        };
        let gap = ServerMessage::Delta {
            session_id: SessionId("session".into()),
            server_instance: ServerInstanceId("server".into()),
            base_revision: 2,
            state_revision: 3,
            delta: zess_protocol::SessionDelta::between(&state, &state),
        };
        let sent = run(
            vec![
                (3, vec![gap]),
                (6, vec![menu(1)]),
                (7, vec![snapshot_with_bindings(3, state, bindings)]),
            ],
            VecDeque::from([
                key(KeyCode::Char(' ')),
                key(KeyCode::Char('a')),
                None,
                if escape { key(KeyCode::Esc) } else { None },
                key(KeyCode::Char(':')),
                Some(Event::Paste("insert".into())),
                None,
                None,
                key(KeyCode::Enter),
                key(KeyCode::Char('x')),
                None,
                None,
            ]),
        );
        assert!(
            sent.iter()
                .any(|message| matches!(message, ClientMessage::Resync { .. }))
        );
        if escape {
            assert!(sent.iter().any(|message| matches!(
                message,
                ClientMessage::CancelCodeActions {
                    id: CodeActionRequestId(1)
                }
            )));
        }
        assert_eq!(edits(&sent), [(1, "x")], "escape={escape}");
        assert!(actions(&sent).is_empty());
    }
}

#[test]
fn closing_help_after_workspace_search_does_not_restore_the_previous_picker() {
    let sent = run(
        vec![(4, vec![menu(1)])],
        VecDeque::from([
            key(KeyCode::Char(' ')),
            key(KeyCode::Char('a')),
            None,
            None,
            key(KeyCode::Char('?')),
            key(KeyCode::Char(' ')),
            key(KeyCode::Char('/')),
            key(KeyCode::Esc),
            key(KeyCode::Char('q')),
            key(KeyCode::Char('i')),
            key(KeyCode::Char('x')),
            None,
            None,
        ]),
    );
    assert!(sent.iter().any(|message| matches!(
        message,
        ClientMessage::DismissCodeActions {
            menu: CodeActionMenuId(19)
        }
    )));
    assert_eq!(edits(&sent), [(1, "x")]);
}
