use zess_protocol::{
    TextRange,
    resource::{PageId, ResourceRequest},
    workspace_view::{
        Axis, DocumentLayer, DocumentPane, DocumentPanes, DocumentViewState, Layer, LayerContent,
        WorkspaceView,
    },
};

use super::*;

#[test]
fn restart_can_save_the_view_when_the_file_arrives_before_the_scratch_is_replaced() {
    let mut state = view_state(
        BufferKind::Text { path: None },
        ViewContent::Text { lines: Vec::new() },
        &["global", "text"],
    );
    let mut workbench = workbench::Workbench::default();
    workbench.synchronize(&state);
    let ServerMessage::Document(scratch) = document_contents() else {
        unreachable!()
    };
    workbench.apply_document(scratch, &state).unwrap();
    let path = Some("note.txt".into());
    state.buffers.push(BufferSummary {
        id: 8,
        kind: BufferKind::Text { path: path.clone() },
        ..state.buffers[0].clone()
    });
    state.workspace.buffers.push(8);
    workbench.synchronize(&state);
    assert!(matches!(
        workbench.document_opened(3, 8, &state),
        Some(workbench::Effect::Command(CommandAction::DiscardScratch {
            buffer_id: 7,
            ..
        }))
    ));

    // The file read and scratch replacement complete before the next render.
    let file = DocumentEvent::Snapshot(DocumentSnapshot {
        buffer_id: 8,
        text: "abc".into(),
        path,
        version: 1,
        modified: false,
        readonly: false,
        language: None,
        history: zess_protocol::document::DocumentHistory::default(),
    });
    workbench.apply_document(file, &state).unwrap();
    state.buffers.remove(0);
    state.workspace.buffers.remove(0);
    state.workspace.current = Some(8);
    state.layout[0].buffer_id = 8;
    state.views[0].buffer_id = 8;
    let ranges = vec![TextRange { anchor: 1, head: 2 }];
    state.views[0].selection = ViewSelection::Text {
        ranges: ranges.clone(),
        primary: 0,
    };
    assert!(workbench.synchronize(&state).is_empty());
    workbench.scratch_discard_result(7);

    assert!(workbench.workspace_view_ready() && workbench.detach_synchronized());
    let saved = workbench.workspace_view(&state);
    let LayerContent::Document {
        buffer_id: 8,
        position: Some(position),
    } = &saved.stacks[&3][0].content
    else {
        panic!("the replacement file should have a saved position");
    };
    assert_eq!(position.ranges, ranges);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The delayed workspace save spans a change to a dirty fullscreen document so the test can check when the detach request actually leaves the client."
)]
fn detach_waiting_for_workspace_positions_is_cancelled_when_a_fullscreen_file_is_dirty() {
    let phase = Arc::new(Phase::default());
    let mut state = view_state(
        BufferKind::Text { path: None },
        ViewContent::Text { lines: Vec::new() },
        &["global", "text"],
    );
    state.buffers[0].modified = true;
    let path = Some("draft.txt".into());
    state.buffers.push(BufferSummary {
        id: 8,
        kind: BufferKind::Text { path: path.clone() },
        modified: false,
        deleted: false,
        lsp: zess_protocol::LanguageServerCapabilities::default(),
        diagnostics: None,
    });
    let private_document = DocumentSnapshot {
        buffer_id: 8,
        version: 1,
        modified: false,
        readonly: false,
        path,
        language: None,
        history: zess_protocol::document::DocumentHistory::default(),
        text: "original".into(),
    };
    let dirty = DocumentSnapshot {
        version: 2,
        modified: true,
        text: "original draft".into(),
        ..private_document.clone()
    };
    let shared_document = DocumentSnapshot {
        buffer_id: 7,
        modified: true,
        path: None,
        ..private_document.clone()
    };
    let workspace_view = WorkspaceView {
        text_panes: Some(DocumentPanes::new(3, 8)),
        layer_watermark: 1,
        stacks: [(
            3,
            vec![Layer {
                id: 1,
                temporary: false,
                content: LayerContent::PageDocument { source: None },
            }],
        )]
        .into(),
        page_document: Some(DocumentLayer {
            layer_id: 1,
            buffer_id: 8,
            previous: DocumentPane {
                buffer_id: 7,
                view_id: 3,
            },
        }),
        ..Default::default()
    };
    let mut registry = Registry::<()>::default();
    registry.register_action(
        "write",
        "Write file",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::Native,
    );
    registry.binding("global", "normal", &["w"], "write");
    let mut stream = ScriptedStream::new(
        phase.clone(),
        vec![
            (
                0,
                vec![
                    ServerMessage::Attached {
                        server_instance: ServerInstanceId("server".into()),
                        context_epoch: 5,
                        documents: vec![shared_document, private_document],
                        workspace_view: Some(workspace_view),
                    },
                    snapshot_with_bindings(1, state, registry.binding_catalog()),
                ],
            ),
            (
                2,
                vec![
                    ServerMessage::Document(DocumentEvent::Snapshot(dirty)),
                    ServerMessage::WorkspaceViewSaved,
                ],
            ),
        ],
        None,
    );
    let mut first_checkpoint = true;
    stream.workspace_view_reply = Box::new(move || {
        (!std::mem::take(&mut first_checkpoint)).then_some(ServerMessage::WorkspaceViewSaved)
    });
    let detach_phase = Arc::new(AtomicUsize::default());
    let observed = detach_phase.clone();
    let current = phase.clone();
    stream.reply = Box::new(move |message| match message {
        ClientMessage::Document(DocumentRequest::Save {
            buffer_id: 8,
            sequence,
            ..
        }) => Some(ServerMessage::Document(DocumentEvent::Saved {
            buffer_id: 8,
            sequence,
            version: 3,
        })),
        ClientMessage::Detach => {
            observed.store(current.load(Ordering::SeqCst), Ordering::SeqCst);
            Some(ServerMessage::Detached {
                disposition: zess_protocol::ClientExitDisposition::Retained,
            })
        }
        _ => None,
    });
    let detach = Some(Event::Key(KeyEvent::new(
        KeyCode::Char('z'),
        KeyModifiers::CONTROL,
    )));
    let mut terminal = ScriptedTerminal {
        phase,
        events: VecDeque::from([
            None,
            detach.clone(),
            None,
            key(KeyCode::Char('w')),
            None,
            detach,
            None,
        ]),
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

    let output = String::from_utf8_lossy(&terminal.output);
    assert!(output.contains("Save with :w or discard with :q!"));
    let detached_at = detach_phase.load(Ordering::SeqCst);
    assert!(detached_at >= 6, "detached at phase {detached_at}");
}

#[test]
fn detach_is_resent_after_reconnect_and_workspace_save() {
    use zess_plugin::review::{ReviewDraft, ReviewDraftTarget};
    use zess_protocol::workspace_view::{WorkspaceDraft, WorkspaceDraftTarget};

    let review = WorkspaceDraftTarget::Review(ReviewDraftTarget::Reply("C2".parse().unwrap()));
    let page = WorkspaceDraftTarget::Page {
        purpose: "commit-message".into(),
        inline: false,
    };
    for (target, editor_transferred, queue_transferred) in [
        (review.clone(), false, false),
        (review, true, true),
        (page.clone(), false, false),
        (page.clone(), true, false),
        (page.clone(), false, true),
        (page, true, true),
    ] {
        let initial = WorkspaceView {
            layer_watermark: 5,
            stacks: [(
                0,
                vec![Layer {
                    id: 5,
                    temporary: false,
                    content: LayerContent::Draft { source: None },
                }],
            )]
            .into(),
            draft: Some(WorkspaceDraft {
                layer_id: 5,
                target,
                text: "editing".into(),
                position: DocumentViewState {
                    ranges: vec![TextRange { anchor: 3, head: 3 }],
                    primary: 0,
                    mode: "insert".into(),
                    scroll: 0,
                    horizontal_scroll: 0,
                    wrapped_anchor: None,
                },
            }),
            review_drafts: vec![ReviewDraft {
                target: ReviewDraftTarget::Reply("C1".parse().unwrap()),
                body: "queued".into(),
            }],
            ..Default::default()
        };
        let mut resumed = initial.clone();
        if editor_transferred {
            resumed.draft = None;
        }
        if queue_transferred {
            resumed.review_drafts.clear();
        }
        // Differing layout metadata forces a checkpoint before the second detach.
        resumed.layer_watermark = 0;
        let saved = retry_detach(initial.clone(), resumed.clone());
        assert_eq!(saved.layer_watermark, initial.layer_watermark);
        assert_eq!(saved.draft, resumed.draft);
        assert_eq!(saved.review_drafts, resumed.review_drafts);
    }
}

fn retry_detach(initial: WorkspaceView, resumed: WorkspaceView) -> WorkspaceView {
    let attachment = |view| ServerMessage::Attached {
        server_instance: ServerInstanceId("server".into()),
        context_epoch: 5,
        documents: Vec::new(),
        workspace_view: Some(view),
    };
    let phase = Arc::new(Phase::default());
    let first = ScriptedStream::new(
        phase.clone(),
        vec![(
            0,
            vec![attachment(initial), snapshot(1, SessionSnapshot::default())],
        )],
        Some(5),
    );
    let first_output = first.output.clone();

    let invalid = SessionSnapshot {
        focused_view: Some(1),
        ..Default::default()
    };
    let mut second = ScriptedStream::new(
        phase.clone(),
        vec![
            (0, vec![attachment(resumed), snapshot(2, invalid)]),
            (7, vec![snapshot(3, SessionSnapshot::default())]),
            (8, vec![ServerMessage::WorkspaceViewSaved]),
        ],
        Some(9),
    );
    let second_output = second.output.clone();
    second.workspace_view_reply = Box::new(|| None);
    let current = phase.clone();
    second.reply = Box::new(move |message| {
        if !matches!(message, ClientMessage::Detach) {
            return None;
        }
        assert!(
            current.load(Ordering::SeqCst) >= 8,
            "detach was resent before the reconnected server confirmed the workspace view",
        );
        Some(ServerMessage::Detached {
            disposition: zess_protocol::ClientExitDisposition::Retained,
        })
    });
    let detach = Some(Event::Key(KeyEvent::new(
        KeyCode::Char('z'),
        KeyModifiers::CONTROL,
    )));
    let mut terminal = ScriptedTerminal {
        phase,
        events: VecDeque::from([None, detach, None, None, None, None, None, None, None]),
        wait_at: None,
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

    let first_sent = messages(&first_output);
    assert_eq!(
        first_sent
            .iter()
            .filter(|message| matches!(message, ClientMessage::Detach))
            .count(),
        1,
    );
    let sent = messages(&second_output)
        .into_iter()
        .filter(|message| {
            matches!(
                message,
                ClientMessage::Resync { .. }
                    | ClientMessage::SaveWorkspaceView { .. }
                    | ClientMessage::Detach
            )
        })
        .collect::<Vec<_>>();
    let [
        ClientMessage::Resync {
            state_revision: 1, ..
        },
        ClientMessage::SaveWorkspaceView { view },
        ClientMessage::Detach,
    ] = sent.as_slice()
    else {
        panic!("detach must follow resynchronization and a single workspace checkpoint");
    };
    view.clone()
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The replayed open and workspace checkpoint share a page identity so the test can verify that the saved layer precedes acknowledgment."
)]
fn a_replayed_page_open_waits_for_the_covered_page_and_its_saved_layer() {
    use zess_plugin::HostRequest;
    use zess_protocol::{
        CommandOutcome,
        resource::{PageDocument, PageSource},
        workspace_view::PagePosition,
    };

    let phase = Arc::new(Phase::default());
    let mut state = view_state(
        BufferKind::Text { path: None },
        ViewContent::Text { lines: Vec::new() },
        &["global", "text"],
    );
    let mut registry = Registry::<()>::default();
    registry.register_command(
        "files",
        "Open Files",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::Request(HostRequest::OpenBuffer {
            focus: false,
            kind: "files".into(),
            argument: serde_json::json!({}),
        }),
    );
    registry.register_command(
        "files.edit-layer",
        "Edit in a layer",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::BufferEvent {
            kind: "files".into(),
            event: "edit-layer".into(),
        },
    );
    registry.register_action(
        "quit",
        "Close manager",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::Native,
    );
    registry.binding("global", "normal", &["q"], "quit");
    registry.binding("global", "normal", &["o"], "files");
    registry.binding("files", "normal", &["e"], "files.edit-layer");
    let bindings = registry.binding_catalog();
    let first = ScriptedStream::new(
        phase.clone(),
        vec![(
            0,
            vec![
                attached(),
                snapshot_with_bindings(1, state.clone(), bindings.clone()),
                document_contents(),
            ],
        )],
        Some(4),
    );
    let first_output = first.output.clone();
    let page_id = PageId {
        context_epoch: 5,
        sequence: 1,
    };
    let mut panes = DocumentPanes::new(3, 7);
    panes.allocate_view();
    let saved = WorkspaceView {
        text_panes: Some(panes),
        layer_watermark: 2,
        page_watermarks: vec![page_id],
        stacks: [(
            3,
            vec![
                Layer {
                    id: 1,
                    temporary: false,
                    content: LayerContent::Document {
                        buffer_id: 7,
                        position: Some(DocumentViewState {
                            ranges: vec![TextRange { anchor: 0, head: 0 }],
                            primary: 0,
                            mode: "normal".into(),
                            scroll: 0,
                            horizontal_scroll: 0,
                            wrapped_anchor: None,
                        }),
                    },
                },
                Layer {
                    id: 2,
                    temporary: false,
                    content: LayerContent::Page(Box::new(PagePosition {
                        page_id,
                        clone_from: None,
                        source: PageSource {
                            kind: "files".into(),
                            argument: serde_json::json!({}),
                        },
                        source_buffer: Some(7),
                        selection: zess_plugin::ItemSelection::default(),
                        scroll: 0,
                        horizontal_scroll: 0,
                        mode: "normal".into(),
                        filter: None,
                        files_expanded: None,
                        inactive_tabs: Vec::new(),
                        preview: None,
                    })),
                },
            ],
        )]
        .into(),
        ..Default::default()
    };

    state.buffers.push(BufferSummary {
        id: 8,
        kind: BufferKind::Text {
            path: Some("page.txt".into()),
        },
        modified: false,
        deleted: false,
        lsp: zess_protocol::LanguageServerCapabilities::default(),
        diagnostics: None,
    });
    let result = move || ServerMessage::CommandResult {
        request_id: RequestId(1),
        server_instance: ServerInstanceId("server".into()),
        result: OperationResult::Completed {
            outcome: CommandOutcome::PageApplied {
                page_id,
                subscription_id: 1,
                navigation: Vec::new(),
                document: Some(PageDocument {
                    buffer_id: 8,
                    line: 1,
                    fullscreen: true,
                }),
            },
            state_revision: 2,
        },
    };
    let other_terminal_page = PageId {
        context_epoch: 6,
        sequence: 1,
    };
    let mut restored = saved.clone();
    restored.page_watermarks.push(other_terminal_page);
    restored.layer_watermark = 3;
    restored.stacks.get_mut(&3).unwrap().push(Layer {
        id: 3,
        temporary: false,
        content: LayerContent::Manager(zess_protocol::workspace_view::ManagerPosition {
            target: 3,
            selection: zess_plugin::ItemSelection::default(),
            scroll: 0,
            selecting: false,
        }),
    });
    let mut second = ScriptedStream::new(
        phase.clone(),
        vec![
            (
                4,
                vec![
                    ServerMessage::Attached {
                        server_instance: ServerInstanceId("server".into()),
                        context_epoch: 7,
                        documents: Vec::new(),
                        workspace_view: Some(restored),
                    },
                    snapshot_with_bindings(2, state, bindings),
                    result(),
                    result(),
                ],
            ),
            (11, vec![ServerMessage::WorkspaceViewSaved]),
            (14, vec![ServerMessage::Exited]),
        ],
        None,
    );
    let second_output = second.output.clone();
    let output = second.output.clone();
    second.workspace_view_reply = Box::new(move || {
        let messages = messages(&output);
        let saved_layer = messages
            .iter()
            .rev()
            .find_map(|message| match message {
                ClientMessage::SaveWorkspaceView { view } => Some(view.page_document.is_some()),
                _ => None,
            })
            .unwrap();
        (!saved_layer).then_some(ServerMessage::WorkspaceViewSaved)
    });
    let time = phase.clone();
    second.reply = Box::new(move |message| match message {
        ClientMessage::QueryOperation {
            request_id: RequestId(1),
            ..
        } if time.load(Ordering::SeqCst) >= 7 => Some(result()),
        ClientMessage::Document(DocumentRequest::Read { buffer_id: 8 }) => {
            assert!(
                time.load(Ordering::SeqCst) >= 7,
                "the document opened while Files was still covered"
            );
            let ServerMessage::Document(DocumentEvent::Snapshot(mut snapshot)) =
                document_contents()
            else {
                unreachable!();
            };
            snapshot.buffer_id = 8;
            snapshot.text = "first line\nsecond line\n".into();
            Some(ServerMessage::Document(DocumentEvent::Snapshot(snapshot)))
        }
        ClientMessage::ResultAck {
            request_id: RequestId(1),
            ..
        } => {
            assert!(
                time.load(Ordering::SeqCst) >= 11,
                "result acknowledged before the workspace view was saved"
            );
            None
        }
        _ => None,
    });
    let mut terminal = ScriptedTerminal {
        phase,
        events: VecDeque::from([
            None,
            key(KeyCode::Char('o')),
            key(KeyCode::Char('e')),
            None,
            None,
            None,
            key(KeyCode::Char('q')),
            None,
            None,
            None,
            None,
            None,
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
    assert!(messages(&first_output).iter().any(
        |message| matches!(message, ClientMessage::Command {
        request_id: RequestId(1), action: CommandAction::Invoke { name, .. }, ..
    } if name == "files.edit-layer")
    ));
    let first_messages = messages(&first_output);
    assert_eq!(
        first_messages
            .iter()
            .rev()
            .find_map(|message| match message {
                ClientMessage::SaveWorkspaceView { view } => Some(view),
                _ => None,
            }),
        Some(&saved)
    );
    let messages = messages(&second_output);
    let saved_position = messages
        .iter()
        .find_map(|message| match message {
            ClientMessage::SaveWorkspaceView { view }
                if view.page_document.is_some_and(|layer| layer.buffer_id == 8) =>
            {
                assert!(view.page_watermarks.contains(&other_terminal_page));
                view.page_document_position.as_ref()
            }
            _ => None,
        })
        .expect("the replayed layer was saved with a cursor position");
    assert_eq!(
        saved_position.ranges,
        [TextRange {
            anchor: 11,
            head: 12
        }]
    );
    assert_eq!(
        messages
            .iter()
            .filter(|message| matches!(
                message,
                ClientMessage::ResultAck {
                    request_id: RequestId(1),
                    ..
                }
            ))
            .count(),
        1
    );
}

#[expect(
    clippy::too_many_lines,
    reason = "The fixture scripts document-open outcomes with the same pane, command identity, and snapshot across uninterrupted delivery or reconnect."
)]
fn complete_document_open(
    path: Option<&str>,
    replacement: Option<u64>,
    input_after_open: KeyCode,
    reconnect: bool,
) -> WorkspaceView {
    let phase = Arc::new(Phase::default());
    let mut state = view_state(
        BufferKind::Text {
            path: Some("host.txt".into()),
        },
        ViewContent::Text { lines: Vec::new() },
        &["global", "text"],
    );
    state.buffers.push(BufferSummary {
        id: 8,
        kind: BufferKind::Text {
            path: Some("other.txt".into()),
        },
        modified: false,
        deleted: false,
        lsp: zess_protocol::LanguageServerCapabilities::default(),
        diagnostics: None,
    });
    state.workspace.buffers.push(8);
    let mut panes = DocumentPanes::new(3, 7);
    let (_, origin) = panes.split(Axis::Vertical);
    panes.set_buffer(origin.view_id, 8);
    let saved = WorkspaceView {
        text_panes: Some(panes),
        ..Default::default()
    };
    let mut registry = Registry::<()>::default();
    let (name, implementation) = path.map_or(("new", CommandImplementation::Native), |path| {
        (
            "open",
            CommandImplementation::Request(zess_plugin::HostRequest::Action {
                name: "open".into(),
                argument: serde_json::json!({"argument": path}),
            }),
        )
    });
    registry.register_action(
        name,
        "Open document",
        zess_plugin::CommandScope::Workspace,
        implementation,
    );
    registry.register_action(
        "focus-next",
        "Focus next pane",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::Native,
    );
    registry.register_action(
        "quit",
        "Close pane",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::Native,
    );
    registry.binding("global", "normal", &["o"], name);
    registry.binding("global", "normal", &["f"], "focus-next");
    registry.binding("global", "normal", &["q"], "quit");
    let bindings = registry.binding_catalog();
    let attachment = |workspace_view| ServerMessage::Attached {
        server_instance: ServerInstanceId("server".into()),
        context_epoch: 5,
        documents: Vec::new(),
        workspace_view: Some(workspace_view),
    };
    let initial = vec![
        attachment(saved.clone()),
        snapshot_with_bindings(1, state.clone(), bindings.clone()),
        document_contents(),
    ];
    let result = ServerMessage::CommandResult {
        request_id: RequestId(1),
        server_instance: ServerInstanceId("server".into()),
        result: OperationResult::Completed {
            outcome: replacement.map_or_else(
                || zess_protocol::CommandOutcome::Failed {
                    error: zess_error::ErrorReport::message("open denied"),
                },
                |buffer_id| zess_protocol::CommandOutcome::DocumentOpened { buffer_id },
            ),
            state_revision: 2,
        },
    };
    if replacement == Some(9) {
        state.buffers.push(BufferSummary {
            id: 9,
            kind: BufferKind::Text { path: None },
            modified: false,
            deleted: false,
            lsp: zess_protocol::LanguageServerCapabilities::default(),
            diagnostics: None,
        });
    }
    let snapshot = snapshot_with_bindings(2, state, bindings);
    let mut terminal = ScriptedTerminal {
        phase: phase.clone(),
        events: VecDeque::from([
            None,
            key(KeyCode::Char('o')),
            key(input_after_open),
            None,
            None,
            None,
            None,
        ]),
        wait_at: reconnect.then_some(4),
        output: Vec::new(),
        mouse: false,
    };
    let mut streams = VecDeque::new();
    let first_output;
    let completion_output;
    if reconnect {
        let first = ScriptedStream::new(phase.clone(), vec![(0, initial)], Some(4));
        first_output = first.output.clone();
        streams.push_back(first);
        let mut second = ScriptedStream::new(
            phase,
            vec![
                (4, vec![attachment(saved), snapshot]),
                (7, vec![ServerMessage::Exited]),
            ],
            None,
        );
        let mut result = Some(result);
        second.reply = Box::new(move |message| {
            if matches!(
                message,
                ClientMessage::QueryOperation {
                    request_id: RequestId(1),
                    ..
                }
            ) {
                result.take()
            } else {
                None
            }
        });
        completion_output = second.output.clone();
        streams.push_back(second);
    } else {
        let stream = ScriptedStream::new(
            phase,
            vec![
                (0, initial),
                (4, vec![snapshot, result]),
                (7, vec![ServerMessage::Exited]),
            ],
            None,
        );
        completion_output = stream.output.clone();
        first_output = stream.output.clone();
        streams.push_back(stream);
    }
    run_connection_with_devices(
        ScriptedFactory(streams),
        &[],
        &mut terminal,
        &mut UnusedClipboard,
    )
    .unwrap();

    assert!(messages(&first_output).into_iter().any(|message| matches!(
        message,
        ClientMessage::Command { request_id: RequestId(1), action: CommandAction::OpenDocument { path: actual }, .. }
            if actual.as_deref() == path
    )));
    if replacement.is_none() {
        assert!(String::from_utf8_lossy(&terminal.output).contains("open denied"));
    }
    messages(&completion_output)
        .into_iter()
        .filter_map(|message| match message {
            ClientMessage::SaveWorkspaceView { view } => Some(view),
            _ => None,
        })
        .next_back()
        .unwrap()
}

#[test]
fn opening_the_host_document_replaces_the_pane_that_requested_it() {
    let pane = complete_document_open(Some("host.txt"), Some(7), KeyCode::Char('f'), false)
        .text_panes
        .unwrap();
    assert_eq!(
        pane.active(),
        DocumentPane {
            view_id: 3,
            buffer_id: 7
        }
    );
    assert_eq!(
        pane.panes()[1],
        DocumentPane {
            view_id: 4,
            buffer_id: 7
        }
    );
}

#[test]
fn reconnect_applies_a_new_document_to_the_pane_that_requested_it() {
    let pane = complete_document_open(None, Some(9), KeyCode::Char('f'), true)
        .text_panes
        .unwrap();
    assert_eq!(
        pane.active(),
        DocumentPane {
            view_id: 3,
            buffer_id: 7
        }
    );
    assert_eq!(
        pane.panes()[1],
        DocumentPane {
            view_id: 4,
            buffer_id: 9
        }
    );
}

#[test]
fn opening_a_document_does_not_replace_another_pane_after_the_origin_closes() {
    let pane = complete_document_open(Some("other.txt"), Some(8), KeyCode::Char('q'), false)
        .text_panes
        .unwrap();
    assert_eq!(
        pane.panes(),
        [DocumentPane {
            view_id: 3,
            buffer_id: 7
        }]
    );
}

#[test]
fn opening_failure_leaves_both_panes_on_their_documents() {
    let pane = complete_document_open(Some("bad.txt"), None, KeyCode::Char('f'), false)
        .text_panes
        .unwrap();
    assert_eq!(
        pane.active(),
        DocumentPane {
            view_id: 3,
            buffer_id: 7
        }
    );
    assert_eq!(
        pane.panes()[1],
        DocumentPane {
            view_id: 4,
            buffer_id: 8
        }
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The command trace follows one scratch replacement from open through discard and quit so exit can be checked against the new buffer identity."
)]
fn quitting_the_new_scratch_exits_after_replacing_the_unused_default_scratch() {
    let phase = Arc::new(Phase::default());
    let state = view_state(
        BufferKind::Text { path: None },
        ViewContent::Text { lines: Vec::new() },
        &["global", "text"],
    );
    let mut registry = Registry::<()>::default();
    registry.register_action(
        "new",
        "New scratch",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::Native,
    );
    registry.register_action(
        "quit",
        "Quit",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::Native,
    );
    registry.binding("global", "normal", &["n"], "new");
    registry.binding("global", "normal", &["q"], "quit");
    let bindings = registry.binding_catalog();
    let initial = snapshot_with_bindings(1, state.clone(), bindings.clone());
    let mut state = state;
    state.buffers.push(BufferSummary {
        id: 8,
        kind: BufferKind::Text { path: None },
        modified: false,
        deleted: false,
        lsp: zess_protocol::LanguageServerCapabilities::default(),
        diagnostics: None,
    });
    state.workspace.buffers.push(8);
    let opened = snapshot_with_bindings(2, state.clone(), bindings.clone());
    state.buffers.remove(0);
    state.workspace = ClientWorkspace {
        buffers: vec![8],
        current: Some(8),
    };
    state.views[0].buffer_id = 8;
    state.layout[0].buffer_id = 8;
    let discarded = snapshot_with_bindings(3, state.clone(), bindings);
    state.client_actions.push(zess_protocol::ClientAction {
        id: 5,
        kind: zess_protocol::ClientActionKind::Close {
            buffer_id: 8,
            force: false,
        },
    });
    let completed = |id, outcome| ServerMessage::CommandResult {
        request_id: RequestId(id),
        server_instance: ServerInstanceId("server".into()),
        result: OperationResult::Completed {
            outcome,
            state_revision: id + 1,
        },
    };
    let stream = ScriptedStream::new(
        phase.clone(),
        vec![
            (0, vec![attached(), initial, document_contents()]),
            (
                3,
                vec![
                    opened,
                    completed(
                        1,
                        zess_protocol::CommandOutcome::DocumentOpened { buffer_id: 8 },
                    ),
                ],
            ),
            (
                5,
                vec![
                    discarded,
                    completed(
                        2,
                        zess_protocol::CommandOutcome::ScratchDiscarded {
                            buffer_id: 7,
                            replacement: 8,
                        },
                    ),
                ],
            ),
            (
                7,
                vec![
                    snapshot(4, state),
                    completed(3, zess_protocol::CommandOutcome::Applied),
                ],
            ),
            (9, vec![ServerMessage::Exited]),
        ],
        None,
    );
    let output = stream.output.clone();
    let mut terminal = ScriptedTerminal {
        phase,
        events: VecDeque::from([
            None,
            key(KeyCode::Char('n')),
            None,
            None,
            None,
            key(KeyCode::Char('q')),
            None,
            None,
            None,
        ]),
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
    let commands: Vec<_> = messages(&output)
        .into_iter()
        .filter_map(|message| match message {
            ClientMessage::Command { action, .. } => Some(action),
            _ => None,
        })
        .collect();
    assert!(matches!(
        commands.as_slice(),
        [CommandAction::OpenDocument { path: None }, CommandAction::DiscardScratch { buffer_id: 7, replacement: 8 }, CommandAction::Request { request: zess_plugin::HostRequest::Action { name, ..}, .. }, CommandAction::ClientExit { buffer_id: 8, .. }] if name == "quit"
    ));
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The two streams record workspace saves for the same pane so the cursor checkpoint sent before disconnect can be compared with the checkpoint on reconnect."
)]
fn reconnect_preserves_the_latest_cursor_position_after_a_save_confirmation_is_lost() {
    let phase = Arc::new(Phase::default());
    let mut state = view_state(
        BufferKind::Text { path: None },
        ViewContent::Text { lines: Vec::new() },
        &["global", "text"],
    );
    state.views[0].selection = ViewSelection::Text {
        ranges: vec![TextRange { anchor: 0, head: 1 }],
        primary: 0,
    };
    let mut registry = Registry::<()>::default();
    for (key, command, description) in [
        ("Left", "move-left", "Move left"),
        ("Right", "move-right", "Move right"),
    ] {
        registry.register_action(
            command,
            description,
            zess_plugin::CommandScope::Workspace,
            CommandImplementation::Native,
        );
        registry.binding("text", "normal", &[key], command);
    }
    let bindings = registry.binding_catalog();
    let contents = || {
        let ServerMessage::Document(DocumentEvent::Snapshot(mut snapshot)) = document_contents()
        else {
            unreachable!();
        };
        snapshot.text = "abc".into();
        ServerMessage::Document(DocumentEvent::Snapshot(snapshot))
    };
    let mut first = ScriptedStream::new(
        phase.clone(),
        vec![(
            0,
            vec![
                attached(),
                snapshot_with_bindings(1, state.clone(), bindings.clone()),
                contents(),
            ],
        )],
        Some(3),
    );
    let mut confirmations = [ServerMessage::WorkspaceViewSaved].into_iter();
    first.workspace_view_reply = Box::new(move || confirmations.next());
    let first_output = first.output.clone();

    let saved = WorkspaceView {
        layer_watermark: 1,
        stacks: [(
            3,
            vec![Layer {
                id: 1,
                temporary: false,
                content: LayerContent::Document {
                    buffer_id: 7,
                    position: Some(DocumentViewState {
                        ranges: vec![TextRange { anchor: 1, head: 2 }],
                        primary: 0,
                        mode: "normal".into(),
                        scroll: 0,
                        horizontal_scroll: 0,
                        wrapped_anchor: None,
                    }),
                },
            }],
        )]
        .into(),
        text_panes: Some(DocumentPanes::new(3, 7)),
        ..Default::default()
    };
    let second = ScriptedStream::new(
        phase.clone(),
        vec![
            (
                4,
                vec![
                    ServerMessage::Attached {
                        server_instance: ServerInstanceId("server".into()),
                        context_epoch: 6,
                        documents: Vec::new(),
                        workspace_view: Some(saved.clone()),
                    },
                    snapshot_with_bindings(2, state, bindings),
                    contents(),
                ],
            ),
            (6, vec![ServerMessage::Exited]),
        ],
        None,
    );
    let second_output = second.output.clone();
    let mut terminal = ScriptedTerminal {
        phase,
        events: VecDeque::from([
            None,
            key(KeyCode::Right),
            key(KeyCode::Left),
            None,
            None,
            None,
        ]),
        wait_at: Some(3),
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

    let saved_views = |output| {
        messages(output)
            .into_iter()
            .filter_map(|message| match message {
                ClientMessage::SaveWorkspaceView { view } => Some(view),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let mut original = saved.clone();
    let LayerContent::Document {
        position: Some(position),
        ..
    } = &mut original.stacks.get_mut(&3).unwrap()[0].content
    else {
        panic!("expected a document position");
    };
    position.ranges = vec![TextRange { anchor: 0, head: 1 }];
    assert_eq!(saved_views(&first_output), [original.clone(), saved]);
    assert_eq!(saved_views(&second_output), [original]);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The queued page crosses a new attachment epoch so subscriptions from that reconnect can show both the retained and newly allocated page identities."
)]
fn reconnect_preserves_a_queued_pages_identity_and_allocates_in_the_new_epoch() {
    let phase = Arc::new(Phase::default());
    let mut registry = Registry::<()>::default();
    for (key, kind) in [("f", "files"), ("g", "git")] {
        registry.register_action(
            kind,
            kind,
            zess_plugin::CommandScope::Workspace,
            CommandImplementation::Request(zess_plugin::HostRequest::OpenBuffer {
                focus: false,
                kind: kind.into(),
                argument: serde_json::Value::Null,
            }),
        );
        registry.binding("global", "normal", &[key], kind);
    }
    let state = view_state(
        BufferKind::Data {
            name: "review".into(),
        },
        ViewContent::Items { rows: Vec::new() },
        &["global", "data", "review"],
    );
    let bindings = registry.binding_catalog();
    let first = ScriptedStream::new(
        phase.clone(),
        vec![(
            0,
            vec![
                attached(),
                snapshot_with_bindings(1, state.clone(), bindings.clone()),
            ],
        )],
        Some(2),
    );
    let first_output = first.output.clone();
    let second = ScriptedStream::new(
        phase.clone(),
        vec![
            (
                3,
                vec![
                    ServerMessage::Attached {
                        server_instance: ServerInstanceId("server".into()),
                        context_epoch: 6,
                        documents: Vec::new(),
                        workspace_view: Some(WorkspaceView::default()),
                    },
                    snapshot_with_bindings(2, state, bindings),
                ],
            ),
            (6, vec![ServerMessage::Exited]),
        ],
        None,
    );
    let second_output = second.output.clone();
    let mut terminal = ScriptedTerminal {
        phase,
        events: VecDeque::from([
            None,
            key(KeyCode::Char('f')),
            None,
            key(KeyCode::Char('g')),
            None,
            None,
        ]),
        wait_at: Some(2),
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

    let subscriptions = |output| {
        messages(output)
            .into_iter()
            .filter_map(|message| match message {
                ClientMessage::Resource {
                    request:
                        ResourceRequest::Subscribe {
                            page_id, source, ..
                        },
                } => Some((source.kind, page_id)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert!(subscriptions(&first_output).is_empty());
    assert_eq!(
        subscriptions(&second_output),
        [
            (
                "files".into(),
                PageId {
                    context_epoch: 5,
                    sequence: 1,
                },
            ),
            (
                "git".into(),
                PageId {
                    context_epoch: 6,
                    sequence: 1,
                },
            ),
        ]
    );
}
