mod documents;
mod page_effects;

use super::*;
use zess_protocol::ClientExitDisposition;

struct Server {
    root: std::path::PathBuf,
    socket: std::path::PathBuf,
    thread: Option<thread::JoinHandle<Result<()>>>,
}

impl Server {
    fn start_with(
        policy: &str,
        create_session: impl FnOnce(std::path::PathBuf, std::path::PathBuf) -> Result<Session>
        + Send
        + 'static,
    ) -> Self {
        let root = std::env::temp_dir().join(format!(
            "zess-lifecycle-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        let config = root.join("init.w");
        fs::write(
            &config,
            format!("set-session-options! : obj 'on-client-exit '{policy}\n"),
        )
        .unwrap();
        let socket = root.join("server.sock");
        let (workspace, endpoint) = (root.clone(), socket.clone());
        let thread = thread::spawn(move || {
            let mut session = create_session(workspace, config)?;
            session.set_name("work".into());
            serve(
                &zess_ipc::NativeLocalIpc,
                &SocketPath::from(endpoint),
                session,
            )
        });
        let server = Self {
            root,
            socket,
            thread: Some(thread),
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while !server.socket.exists() {
            assert!(!server.thread.as_ref().unwrap().is_finished());
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        server
    }

    fn start(policy: &str) -> Self {
        Self::start_with(policy, |workspace, config| {
            Session::new(workspace, &[], Some(config))
        })
    }

    fn connect(&self) -> (UnixStream, BufReader<UnixStream>) {
        let stream = UnixStream::connect(&self.socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let reader = BufReader::new(stream.try_clone().unwrap());
        (stream, reader)
    }

    fn status(&self) -> ServerMessage {
        let (mut stream, mut reader) = self.connect();
        hello(&mut stream, &mut reader);
        framing::write(&mut stream, &ClientMessage::Status).unwrap();
        receive(&mut reader)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Ok(mut stream) = UnixStream::connect(&self.socket) {
            let _ = framing::write(
                &mut stream,
                &ClientMessage::Hello {
                    version: VersionInfo::new(zess_build::version()),
                },
            );
            let _ = framing::write(&mut stream, &ClientMessage::Stop { force: true });
        }
        if let Some(thread) = self.thread.take() {
            let result = thread.join();
            if !thread::panicking() {
                result.unwrap().unwrap();
            }
        }
        fs::remove_dir_all(&self.root).unwrap();
    }
}

#[test]
fn session_status_is_available_before_the_protocol_handshake() {
    let server = Server::start("keep");
    let (mut stream, mut reader) = server.connect();
    framing::write(&mut stream, &ClientMessage::Status).unwrap();
    let ServerMessage::Status {
        version,
        name,
        workspace,
        ..
    } = receive(&mut reader)
    else {
        panic!("status expected")
    };
    assert_eq!(version, VersionInfo::new(zess_build::version()));
    assert_eq!(name.as_deref(), Some("work"));
    assert_eq!(workspace, server.root.to_string_lossy());
}

fn receive(reader: &mut BufReader<UnixStream>) -> ServerMessage {
    let mut line = String::new();
    assert!(reader.read_line(&mut line).unwrap() > 0);
    serde_json::from_str(&line).unwrap()
}

fn hello(stream: &mut UnixStream, reader: &mut BufReader<UnixStream>) {
    framing::write(
        stream,
        &ClientMessage::Hello {
            version: VersionInfo::new(zess_build::version()),
        },
    )
    .unwrap();
    assert!(
        matches!(receive(reader), ServerMessage::Hello { version } if version == VersionInfo::new(zess_build::version()))
    );
}

fn assert_incompatible_hello_closes_connection(server: &Server, request: &ClientMessage) {
    let (mut stream, mut reader) = server.connect();
    let version = VersionInfo::new(zess_build::version());
    let mut requests = framing::encode(&ClientMessage::Hello {
        version: VersionInfo {
            protocol_version: version.protocol_version + 1,
            build_id: version.build_id.clone(),
        },
    })
    .unwrap();
    requests.extend(framing::encode(request).unwrap());
    stream.write_all(&requests).unwrap();

    assert!(
        matches!(receive(&mut reader), ServerMessage::Hello { version: actual } if actual == version)
    );
    assert_eq!(reader.read(&mut [0]).unwrap(), 0);
}

#[test]
fn stopping_requires_a_matching_protocol_version() {
    let server = Server::start("keep");
    let (mut stream, mut reader) = server.connect();
    framing::write(&mut stream, &ClientMessage::Stop { force: true }).unwrap();
    assert!(
        matches!(receive(&mut reader), ServerMessage::Rejected { reason } if reason.contains("Hello"))
    );
    assert_incompatible_hello_closes_connection(&server, &ClientMessage::Stop { force: true });
    assert!(
        matches!(server.status(), ServerMessage::Status { name: Some(name), .. } if name == "work")
    );
}

fn request_replacement(
    server: &Server,
    session_id: SessionId,
    server_instance: ServerInstanceId,
    force: bool,
) -> ServerMessage {
    let (mut stream, mut reader) = server.connect();
    framing::write(
        &mut stream,
        &ClientMessage::StopForReplacement {
            expected_session: session_id,
            expected_instance: server_instance,
            force,
        },
    )
    .unwrap();
    receive(&mut reader)
}

#[test]
fn replacing_a_session_checks_its_identity_and_whether_a_terminal_is_attached() {
    let mut server = Server::start("keep");
    let ServerMessage::Status {
        session_id,
        server_instance,
        stop_for_replacement: true,
        attached: false,
        modified: false,
        ..
    } = server.status()
    else {
        panic!("a clean detached session must advertise replacement support");
    };

    let (mut terminal, mut reader) = server.connect();
    hello(&mut terminal, &mut reader);
    framing::write(
        &mut terminal,
        &ClientMessage::Attach {
            expected_session: Some(session_id.clone()),
            client_id: "active-terminal".into(),
            width: 80,
            height: 24,
            files: Vec::new(),
            initial_documents: false,
        },
    )
    .unwrap();
    assert!(matches!(
        receive(&mut reader),
        ServerMessage::Attached { .. }
    ));
    assert!(matches!(
        receive(&mut reader),
        ServerMessage::Snapshot { .. }
    ));

    assert!(matches!(
        request_replacement(
            &server,
            session_id.clone(),
            ServerInstanceId("different-instance".into()),
            true,
        ),
        ServerMessage::Rejected { .. },
    ));
    assert!(matches!(
        request_replacement(&server, session_id.clone(), server_instance.clone(), false),
        ServerMessage::Rejected { .. },
    ));

    framing::write(&mut terminal, &ClientMessage::Detach).unwrap();
    assert!(matches!(
        receive(&mut reader),
        ServerMessage::Detached { .. }
    ));
    assert!(matches!(
        request_replacement(&server, session_id, server_instance, false),
        ServerMessage::Exited,
    ));
    server.thread.take().unwrap().join().unwrap().unwrap();
}

#[test]
fn replacing_a_detached_session_with_unsaved_changes_requires_force() {
    let mut server = Server::start_with("keep", |workspace, config| {
        let file = workspace.join("note.txt");
        fs::write(&file, "original")?;
        let mut session = Session::new(workspace, &[file], Some(config))?;
        for key in ["i", "x", "Esc"] {
            session.input(key);
        }
        Ok(session)
    });
    let ServerMessage::Status {
        session_id,
        server_instance,
        attached: false,
        modified: true,
        ..
    } = server.status()
    else {
        panic!("the detached session must have an unsaved edit");
    };
    assert!(matches!(
        request_replacement(&server, session_id.clone(), server_instance.clone(), false),
        ServerMessage::Rejected { .. },
    ));
    assert!(matches!(
        request_replacement(&server, session_id, server_instance, true),
        ServerMessage::Exited,
    ));
    server.thread.take().unwrap().join().unwrap().unwrap();
    assert_eq!(
        fs::read_to_string(server.root.join("note.txt")).unwrap(),
        "original"
    );
}

#[test]
fn attaching_requires_a_matching_protocol_version() {
    let server = Server::start("keep");
    let path = server.root.join("new-file");
    fs::write(&path, "must remain unopened\n").unwrap();

    assert_incompatible_hello_closes_connection(
        &server,
        &ClientMessage::Attach {
            expected_session: None,
            client_id: "client".into(),
            width: 80,
            height: 24,
            initial_documents: false,
            files: vec![path.to_string_lossy().into_owned()],
        },
    );

    let (mut stream, mut reader) = server.connect();
    let version = VersionInfo::new(zess_build::version());
    framing::write(
        &mut stream,
        &ClientMessage::Hello {
            version: VersionInfo::new(format!("{}-other", version.build_id)),
        },
    )
    .unwrap();
    assert!(
        matches!(receive(&mut reader), ServerMessage::Hello { version: actual } if actual == version)
    );
    framing::write(
        &mut stream,
        &ClientMessage::Attach {
            expected_session: None,
            client_id: "client".into(),
            width: 80,
            height: 24,
            initial_documents: false,
            files: vec![],
        },
    )
    .unwrap();

    assert!(matches!(
        receive(&mut reader),
        ServerMessage::Attached { .. }
    ));
    let ServerMessage::Snapshot { state, .. } = receive(&mut reader) else {
        panic!("snapshot expected")
    };
    assert_eq!(state.buffers.len(), 1);
    assert!(matches!(
        state.buffers[0].kind,
        zess_protocol::BufferKind::Text { path: None }
    ));
}

#[test]
fn attaching_to_a_different_session_does_not_open_files() {
    let server = Server::start("keep");
    let (mut stream, mut reader) = server.connect();
    hello(&mut stream, &mut reader);
    framing::write(
        &mut stream,
        &ClientMessage::Attach {
            expected_session: Some(SessionId("gone".into())),
            client_id: "client".into(),
            width: 80,
            height: 24,
            initial_documents: false,
            files: vec![server.root.join("new-file").to_string_lossy().into_owned()],
        },
    )
    .unwrap();
    assert!(
        matches!(receive(&mut reader), ServerMessage::Rejected { reason } if reason.contains("session identity"))
    );
    let ServerMessage::Status {
        session_id,
        attached,
        ..
    } = server.status()
    else {
        panic!("status expected")
    };
    assert!(!attached);
    let (mut stream, mut reader) = server.connect();
    hello(&mut stream, &mut reader);
    framing::write(
        &mut stream,
        &ClientMessage::Attach {
            expected_session: Some(session_id),
            client_id: "client".into(),
            width: 80,
            height: 24,
            initial_documents: false,
            files: vec![],
        },
    )
    .unwrap();
    assert!(matches!(
        receive(&mut reader),
        ServerMessage::Attached { .. }
    ));
    let ServerMessage::Snapshot { state, .. } = receive(&mut reader) else {
        panic!("snapshot expected")
    };
    assert_eq!(state.buffers.len(), 1);
    assert!(matches!(
        state.buffers[0].kind,
        zess_protocol::BufferKind::Text { path: None }
    ));
}

#[test]
fn an_attached_terminal_requires_a_matching_session_id_to_reconnect() {
    let server = Server::start("keep");
    let (mut original, mut reader) = server.connect();
    hello(&mut original, &mut reader);
    let attach = |client: &str, expected_session| ClientMessage::Attach {
        expected_session,
        client_id: client.into(),
        width: 80,
        height: 24,
        initial_documents: false,
        files: vec![],
    };
    framing::write(&mut original, &attach("terminal", None)).unwrap();
    assert!(matches!(
        receive(&mut reader),
        ServerMessage::Attached { .. }
    ));
    let ServerMessage::Snapshot { session_id, .. } = receive(&mut reader) else {
        panic!("snapshot expected")
    };

    for (client, expected_session, rejection) in [
        ("terminal", None, "session identity"),
        (
            "terminal",
            Some(SessionId("gone".into())),
            "session identity",
        ),
    ] {
        let (mut candidate, mut reader) = server.connect();
        hello(&mut candidate, &mut reader);
        framing::write(&mut candidate, &attach(client, expected_session)).unwrap();
        assert!(
            matches!(receive(&mut reader), ServerMessage::Rejected { reason } if reason.contains(rejection))
        );
    }

    framing::write(
        &mut original,
        &ClientMessage::Resync {
            session_id,
            state_revision: 0,
        },
    )
    .unwrap();
    assert!(matches!(
        receive(&mut reader),
        ServerMessage::Snapshot { .. }
    ));
}

#[test]
fn a_new_terminal_recovers_the_last_confirmed_workspace_view() {
    use zess_protocol::workspace_view::{
        Axis, DocumentPanes, DocumentView, DocumentViewState, WorkspaceDraft, WorkspaceView,
    };

    let server = Server::start("stop-if-unused");
    let attach = |client: &str| {
        let (mut stream, mut reader) = server.connect();
        hello(&mut stream, &mut reader);
        framing::write(
            &mut stream,
            &ClientMessage::Attach {
                expected_session: None,
                client_id: client.to_owned(),
                width: 80,
                height: 24,
                initial_documents: false,
                files: vec![],
            },
        )
        .unwrap();
        let ServerMessage::Attached { workspace_view, .. } = receive(&mut reader) else {
            panic!("attachment expected")
        };
        let ServerMessage::Snapshot { state, .. } = receive(&mut reader) else {
            panic!("snapshot expected")
        };
        (stream, reader, workspace_view, state)
    };
    let (mut first, mut reader, saved, state) = attach("first");
    assert!(saved.is_none());
    let buffer_id = state.workspace.current.unwrap();
    let mut text_panes = DocumentPanes::new(state.focused_view.unwrap(), buffer_id);
    let (_, pane) = text_panes.split(Axis::Vertical);
    let view = WorkspaceView {
        text_panes: Some(text_panes),
        documents: vec![DocumentView {
            buffer_id,
            view_id: pane.view_id,
            state: DocumentViewState {
                ranges: vec![zess_protocol::TextRange { anchor: 0, head: 0 }],
                primary: 0,
                mode: "insert".into(),
                scroll: 0,
                horizontal_scroll: 0,
            },
        }],
        draft: Some(WorkspaceDraft {
            purpose: "commit-message".into(),
            text: "界".repeat(MAX_INPUT_BYTES / 3 + 1),
            inline: false,
            position: DocumentViewState {
                ranges: vec![zess_protocol::TextRange { anchor: 0, head: 0 }],
                primary: 0,
                mode: "insert".into(),
                scroll: 0,
                horizontal_scroll: 0,
            },
        }),
        ..Default::default()
    };
    let message = ClientMessage::SaveWorkspaceView { view: view.clone() };
    let json = serde_json::to_string(&message).unwrap();
    assert!(json.len() > MAX_INPUT_BYTES);
    for (part, last) in zess_protocol::chunks::json_parts(&json, MAX_INPUT_BYTES) {
        let frame = framing::encode(&ClientMessage::Chunk {
            json: part.into(),
            last,
        })
        .unwrap();
        assert!(frame.len() <= MAX_INPUT_BYTES);
        first.write_all(&frame).unwrap();
    }
    framing::write(&mut first, &ClientMessage::Detach).unwrap();
    loop {
        if matches!(receive(&mut reader), ServerMessage::WorkspaceViewSaved) {
            break;
        }
    }
    assert!(matches!(
        receive(&mut reader),
        ServerMessage::Detached {
            disposition: ClientExitDisposition::Retained
        }
    ));
    let (_, _, restored, _) = attach("second");
    assert_eq!(restored.as_ref(), Some(&view));
}

#[test]
fn normal_quit_reports_whether_the_session_will_stop() {
    for (policy, concurrent, expected) in [
        ("keep", false, ClientExitDisposition::Retained),
        ("stop-if-unused", false, ClientExitDisposition::Stopping),
        ("stop-if-unused", true, ClientExitDisposition::Retained),
    ] {
        let mut server = Server::start(policy);
        let path = server.root.join("note.txt");
        fs::write(&path, "clean document").unwrap();
        let (mut stream, mut reader) = server.connect();
        hello(&mut stream, &mut reader);
        framing::write(
            &mut stream,
            &ClientMessage::Attach {
                expected_session: None,
                client_id: "client".into(),
                width: 80,
                height: 24,
                initial_documents: false,
                files: vec![path.to_string_lossy().into_owned()],
            },
        )
        .unwrap();
        let ServerMessage::Attached {
            server_instance, ..
        } = receive(&mut reader)
        else {
            panic!("attachment expected")
        };
        let ServerMessage::Snapshot { mut state, .. } = receive(&mut reader) else {
            panic!("snapshot expected")
        };
        let other = concurrent.then(|| {
            let (mut stream, mut reader) = server.connect();
            hello(&mut stream, &mut reader);
            framing::write(
                &mut stream,
                &ClientMessage::Attach {
                    expected_session: None,
                    client_id: "other-terminal".into(),
                    width: 80,
                    height: 24,
                    initial_documents: false,
                    files: vec![],
                },
            )
            .unwrap();
            assert!(matches!(
                receive(&mut reader),
                ServerMessage::Attached { .. }
            ));
            assert!(matches!(
                receive(&mut reader),
                ServerMessage::Snapshot { .. }
            ));
            (stream, reader)
        });
        framing::write(
            &mut stream,
            &ClientMessage::Command {
                request_id: RequestId(1),
                server_instance: server_instance.clone(),
                action: CommandAction::CommandLine { text: "q".into() },
            },
        )
        .unwrap();
        loop {
            match receive(&mut reader) {
                ServerMessage::Delta { delta, .. } => delta.apply(&mut state),
                ServerMessage::CommandResult { .. } => break,
                _ => {}
            }
        }
        let (action_id, buffer_id) = state
            .client_actions
            .iter()
            .find_map(|action| match action.kind {
                zess_protocol::ClientActionKind::Close {
                    buffer_id,
                    force: false,
                } => Some((action.id, buffer_id)),
                _ => None,
            })
            .expect("close expected");
        assert!(state.buffers.iter().any(|buffer| buffer.id == buffer_id
            && matches!(&buffer.kind, zess_protocol::BufferKind::Text { path: Some(open) }
                    if std::path::Path::new(open) == path.as_path())));
        framing::write(
            &mut stream,
            &ClientMessage::Command {
                request_id: RequestId(2),
                server_instance,
                action: CommandAction::ClientExit {
                    action_id,
                    buffer_id,
                },
            },
        )
        .unwrap();
        loop {
            if let ServerMessage::Detached { disposition } = receive(&mut reader) {
                assert_eq!(disposition, expected);
                break;
            }
        }
        assert_eq!(reader.read(&mut [0]).unwrap(), 0);
        if expected == ClientExitDisposition::Stopping {
            server.thread.take().unwrap().join().unwrap().unwrap();
        } else {
            assert!(matches!(
                server.status(),
                ServerMessage::Status {
                    attached,
                    ..
                } if attached == concurrent
            ));
        }
        drop(other);
    }
}

#[test]
fn file_page_updates_follow_the_subscribed_selection() {
    use zess_plugin::{HostRequest, ItemNavigation, ItemSelection, PreviewContent, PreviewPane};
    use zess_protocol::resource::{PageInput, PageSource, ResourceEvent, ResourceRequest};

    let server = Server::start("keep");
    fs::write(server.root.join("first.txt"), "first document").unwrap();
    fs::write(server.root.join("second.txt"), "second document").unwrap();
    let (mut stream, mut reader) = server.connect();
    hello(&mut stream, &mut reader);
    framing::write(
        &mut stream,
        &ClientMessage::Attach {
            expected_session: None,
            client_id: "files-client".into(),
            width: 80,
            height: 24,
            initial_documents: false,
            files: vec![],
        },
    )
    .unwrap();
    while !matches!(receive(&mut reader), ServerMessage::Snapshot { .. }) {}
    let mut input = PageInput {
        generation: 1,
        selection: ItemSelection::default(),
        mode: "normal".into(),
        filter: None,
        register: None,
        source_buffer: None,
        width: 40,
        active: true,
        preview_width: 39,
        preview_height: 22,
    };
    framing::write(
        &mut stream,
        &ClientMessage::Resource {
            request: ResourceRequest::Subscribe {
                subscription_id: 8,
                page_id: zess_protocol::resource::PageId {
                    context_epoch: 0,
                    sequence: 8,
                },
                clone_from: None,
                source: PageSource {
                    kind: "files".into(),
                    argument: serde_json::json!({}),
                },
                input: input.clone(),
            },
        },
    )
    .unwrap();
    loop {
        let ServerMessage::Resource { update } = receive(&mut reader) else {
            continue;
        };
        if update.subscription_id == 8
            && update.generation == 1
            && update
                .output
                .display
                .is_some_and(|display| display.rows.iter().any(|row| row.id == "second.txt"))
        {
            break;
        }
    }
    input.generation = 2;
    input.selection = ItemSelection {
        primary: Some("second.txt".into()),
        anchor: Some("second.txt".into()),
        selected: vec!["second.txt".into()],
    };
    framing::write(
        &mut stream,
        &ClientMessage::Resource {
            request: ResourceRequest::Update {
                subscription_id: 8,
                input,
                event: ResourceEvent::Select {
                    navigation: ItemNavigation::Step,
                },
            },
        },
    )
    .unwrap();
    loop {
        let ServerMessage::Resource { update } = receive(&mut reader) else {
            continue;
        };
        if update.subscription_id == 8
            && update.generation == 2
            && update.output.requests.iter().any(|request| {
                matches!(request,
                    HostRequest::PreviewGroup { panes, .. }
                        if panes.iter().any(|pane| matches!(pane, PreviewPane::Surface {
                            path, content: PreviewContent::Text { text }, ..
                        } if path == "second.txt" && text == "second document"))
                )
            })
        {
            break;
        }
    }
}

#[test]
fn each_terminal_keeps_its_own_layout_revision_and_focus() {
    let server = Server::start("keep");
    let attach = |client, width, height| {
        let (mut stream, mut reader) = server.connect();
        hello(&mut stream, &mut reader);
        framing::write(
            &mut stream,
            &ClientMessage::Attach {
                expected_session: None,
                client_id: client,
                width,
                height,
                initial_documents: false,
                files: vec![],
            },
        )
        .unwrap();
        assert!(matches!(
            receive(&mut reader),
            ServerMessage::Attached { .. }
        ));
        let ServerMessage::Snapshot {
            session_id,
            server_instance,
            state_revision,
            state,
            ..
        } = receive(&mut reader)
        else {
            panic!("expected first terminal snapshot");
        };
        (
            stream,
            reader,
            session_id,
            server_instance,
            state_revision,
            state,
        )
    };
    let (mut first, mut first_reader, session, instance, first_revision, mut first_state) =
        attach("first".into(), 100, 30);
    let (mut second, mut second_reader, second_session, _, second_revision, mut second_state) =
        attach("second".into(), 60, 20);
    assert_eq!(session, second_session);
    assert_eq!(first_state.layout[0].width, 100);
    assert_eq!(second_state.layout[0].width, 60);
    let first_focus = first_state.focused_view;
    let second_focus = second_state.focused_view;
    assert_ne!(first_focus, second_focus);

    framing::write(
        &mut first,
        &ClientMessage::Command {
            request_id: RequestId(1),
            server_instance: instance.clone(),
            action: CommandAction::CommandLine {
                text: "vsplit".into(),
            },
        },
    )
    .unwrap();
    let mut revision = first_revision;
    let mut split = false;
    while !split {
        match receive(&mut first_reader) {
            ServerMessage::Delta {
                base_revision,
                state_revision,
                delta,
                ..
            } => {
                assert_eq!(base_revision, revision);
                revision = state_revision;
                delta.apply(&mut first_state);
            }
            ServerMessage::CommandResult {
                result:
                    OperationResult::Completed {
                        outcome: CommandOutcome::Applied,
                        state_revision,
                    },
                ..
            } => {
                assert_eq!(state_revision, revision);
                split = true;
            }
            other => panic!("unexpected split response {other:?}"),
        }
    }
    assert_eq!(first_state.layout.len(), 2);
    assert_ne!(first_state.focused_view, first_focus);

    framing::write(
        &mut second,
        &ClientMessage::Resize {
            width: 70,
            height: 25,
        },
    )
    .unwrap();
    let mut revision = second_revision;
    loop {
        let ServerMessage::Delta {
            base_revision,
            state_revision,
            delta,
            ..
        } = receive(&mut second_reader)
        else {
            continue;
        };
        assert_eq!(base_revision, revision);
        revision = state_revision;
        delta.apply(&mut second_state);
        assert_eq!(second_state.layout.len(), 1);
        assert_eq!(second_state.focused_view, second_focus);
        if second_state.layout[0].width == 70 {
            break;
        }
        assert_eq!(second_state.layout[0].width, 60);
    }
    assert!(matches!(
        server.status(),
        ServerMessage::Status { attached: true, .. }
    ));
}
