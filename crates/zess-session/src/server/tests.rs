mod clipboard;
mod lifecycle;

use std::fs;
use std::io::{BufRead, BufReader};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use zess_ipc::Listener;
use zess_protocol::{CommandAction, CommandTarget, RequestId};

use super::*;

fn focused_invocation(state: &SessionSnapshot, name: &str) -> CommandAction {
    let view = state
        .views
        .iter()
        .find(|view| Some(view.view_id) == state.focused_view)
        .expect("the test command requires a focused view");
    CommandAction::Invoke {
        target: CommandTarget::View {
            view_id: view.view_id,
            buffer_id: view.buffer_id,
        },
        name: name.into(),
        argument: serde_json::Value::Null,
    }
}

fn workspace_files_contains(update: &zess_protocol::resource::ResourceUpdate, path: &str) -> bool {
    use zess_plugin::{FileTreeListing, WorkspaceFileEntry, file_tree_parent};
    use zess_protocol::resource::PageCacheKey;

    let Some(files) = &update.output.workspace_files else {
        return false;
    };
    let parent = file_tree_parent(path);
    if files.directories.get(parent) != Some(&FileTreeListing::Ready) {
        return false;
    }
    let contains_file = |entries: &[WorkspaceFileEntry]| {
        entries
            .iter()
            .any(|entry| entry.path == path && !entry.directory)
    };
    files.entries.get(parent).is_some_and(|entries| contains_file(entries))
        || update.cache.directories.iter().any(|directory| {
            matches!(&directory.entry.key, PageCacheKey::FileTreeDirectory(key) if key.path == parent)
                && directory.data.as_ref().and_then(|data| data.entries.as_deref())
                    .is_some_and(contains_file)
        })
}

fn stop_test_server(socket: &Path) -> Result<()> {
    let stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(stream);
    let version = VersionInfo::new(zess_build::version());
    framing::write(
        reader.get_mut(),
        &ClientMessage::Hello {
            version: version.clone(),
        },
    )?;
    let mut line = String::new();
    reader.read_line(&mut line)?;
    anyhow::ensure!(
        matches!(serde_json::from_str(&line)?, ServerMessage::Hello { version: server } if server == version),
        "test server did not confirm the stop connection's handshake"
    );

    framing::write(reader.get_mut(), &ClientMessage::Stop { force: true })?;
    line.clear();
    reader.read_line(&mut line)?;
    anyhow::ensure!(
        matches!(serde_json::from_str(&line)?, ServerMessage::Exited),
        "test server did not confirm the stop request"
    );
    Ok(())
}

fn finish_test_server(root: &Path, socket: &Path, server: Option<thread::JoinHandle<Result<()>>>) {
    let stopped = server.map(|server| {
        if !server.is_finished() {
            stop_test_server(socket)?;
        }
        server
            .join()
            .map_err(|_| anyhow::anyhow!("test server thread panicked"))?
    });
    let removed = fs::remove_dir_all(root);
    if !thread::panicking() {
        if let Some(stopped) = stopped {
            stopped.unwrap();
        }
        removed.unwrap();
    }
}

pub(super) fn stream_pair() -> (Stream, Stream) {
    static NEXT_SOCKET: AtomicU64 = AtomicU64::new(0);
    let socket = SocketPath::from(std::env::temp_dir().join(format!(
        "zess-session-ipc-{}-{}.sock",
        std::process::id(),
        NEXT_SOCKET.fetch_add(1, Ordering::Relaxed)
    )));
    let listener = Listener::bind(&socket).unwrap();
    let client = Stream::connect(&socket).unwrap();
    let server = listener.accept().unwrap();
    (server, client)
}

fn message_command(text: String) -> ClientMessage {
    ClientMessage::Command {
        request_id: RequestId(1),
        server_instance: ServerInstanceId("instance".into()),
        action: CommandAction::Request {
            target: CommandTarget::Document { buffer_id: 2 },
            request: zess_plugin::HostRequest::Message { text },
        },
    }
}

#[test]
fn a_limit_sized_input_and_the_next_message_can_share_a_socket_read() {
    for eof in [false, true] {
        let (server, mut client) = stream_pair();
        let mut connection = Connection::new(server, &Readiness::default()).unwrap();
        let envelope = framing::encode(&message_command(String::new()))
            .unwrap()
            .len();
        let text = "x".repeat(MAX_INPUT_BYTES - envelope);
        let message = framing::encode(&message_command(text.clone())).unwrap();
        assert_eq!(message.len(), MAX_INPUT_BYTES);
        // Earlier reads retained the prefix; the tail and the next frame arrive together.
        let split = message.len() - 100;
        connection
            .input
            .push(&message[..split], MAX_INPUT_BYTES)
            .unwrap();
        let mut tail = message[split..].to_vec();
        tail.extend(
            framing::encode(&ClientMessage::Resize {
                width: 100,
                height: 31,
            })
            .unwrap(),
        );
        client.write_all(&tail).unwrap();
        if eof {
            client.shutdown(Shutdown::Write).unwrap();
        }

        let messages = connection.receive().unwrap();
        assert_eq!(messages.len(), 2);
        assert!(matches!(&messages[0], ClientMessage::Command {
            request_id, server_instance, action: CommandAction::Request {
                target: CommandTarget::Document { buffer_id: 2 },
                request: zess_plugin::HostRequest::Message { text: actual },
            },
        } if *request_id == RequestId(1) && server_instance.0 == "instance" && actual == &text));
        assert!(matches!(
            &messages[1],
            ClientMessage::Resize {
                width: 100,
                height: 31
            }
        ));
        assert_eq!(connection.eof, eof);
    }
}

#[test]
fn an_input_message_over_the_limit_is_rejected() {
    let (server, mut client) = stream_pair();
    let mut connection = Connection::new(server, &Readiness::default()).unwrap();
    let message = framing::encode(&message_command("x".repeat(MAX_INPUT_BYTES))).unwrap();
    connection
        .input
        .push(&message[..MAX_INPUT_BYTES], MAX_INPUT_BYTES)
        .unwrap();
    client.write_all(&message[MAX_INPUT_BYTES..]).unwrap();

    assert!(
        connection.receive().is_err(),
        "oversized input was accepted"
    );
}

fn receive_in_bounded_frames(message: &ServerMessage) -> ServerMessage {
    let (stream, _client) = stream_pair();
    let mut connection = Connection::new(stream, &Readiness::default()).unwrap();
    connection.send(message).unwrap();
    assert!(connection.output.len() > 1);
    let mut stream = zess_protocol::chunks::MessageStream::default();
    for frame in connection.output {
        assert!(frame.len() <= MAX_MESSAGE_BYTES);
        let ServerMessage::Chunk { json, last } = serde_json::from_slice(&frame).unwrap() else {
            panic!("expected a message fragment");
        };
        let received = stream.server(json, last).unwrap();
        if last {
            return received.expect("missing message");
        }
        assert!(received.is_none());
    }
    panic!("missing end of message")
}

#[test]
fn a_large_initial_document_arrives_in_bounded_frames() {
    let text = "\"界".repeat(MAX_MESSAGE_BYTES / 5);
    let document = zess_protocol::document::DocumentSnapshot {
        buffer_id: 7,
        version: 1,
        modified: false,
        readonly: false,
        language: None,
        path: None,
        history: zess_protocol::document::DocumentHistory::default(),
        text: text.clone(),
    };
    let received = receive_in_bounded_frames(&ServerMessage::Attached {
        server_instance: ServerInstanceId("server".into()),
        context_epoch: 1,
        workspace_view: None,
        documents: vec![document],
    });
    assert!(matches!(
        received,
        ServerMessage::Attached { documents, .. }
            if matches!(&documents[..], [document] if document.text == text)
    ));
}

#[test]
fn a_large_resource_update_arrives_in_bounded_frames() {
    let original = "\"界".repeat(MAX_MESSAGE_BYTES / 5);
    let update = zess_protocol::resource::ResourceUpdate {
        cache: zess_protocol::resource::ResourceCacheUpdate::default(),
        kind: zess_protocol::resource::ResourceUpdateKind::default(),
        subscription_id: 8,
        generation: 12,
        document_scoped: false,
        output: zess_plugin::PluginOutput {
            requests: vec![zess_plugin::HostRequest::Message {
                text: original.clone(),
            }],
            ..Default::default()
        },
        metadata: None,
        patch_revision: None,
        document: None,
    };
    let ServerMessage::Resource { update: received } =
        receive_in_bounded_frames(&ServerMessage::Resource { update })
    else {
        panic!("missing resource update");
    };
    assert_eq!((received.subscription_id, received.generation), (8, 12));
    assert!(
        matches!(&received.output.requests[..], [zess_plugin::HostRequest::Message {text}] if text == &original)
    );
}

#[test]
fn a_large_yank_result_arrives_in_bounded_frames() {
    let instance = ServerInstanceId("instance".into());
    let value = "\"界".repeat(MAX_MESSAGE_BYTES / 5);
    let result = OperationResult::Completed {
        outcome: CommandOutcome::Yanked {
            values: vec![value],
            register: 'a',
        },
        state_revision: 3,
    };
    let received = receive_in_bounded_frames(&ServerMessage::CommandResult {
        request_id: RequestId(7),
        server_instance: instance.clone(),
        result: result.clone(),
    });
    assert!(matches!(
        received,
        ServerMessage::CommandResult {
            request_id: RequestId(7),
            server_instance,
            result: received,
        } if server_instance == instance && received == result
    ));
}

#[test]
fn oversized_clipboard_writes_leave_the_connection_usable() {
    let (server, client) = stream_pair();
    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut connection = Connection::new(server, &Readiness::default()).unwrap();
    // Each NUL is six bytes in JSON, so the envelope crosses the limit
    // even though the selected text itself is smaller than the limit.
    let message = ServerMessage::ClipboardWrite {
        text: "\0".repeat(MAX_MESSAGE_BYTES / 6),
    };
    assert!(connection.send(&message).is_err());
    connection.send(&ServerMessage::Exited).unwrap();
    connection.flush().unwrap();
    connection.stream.shutdown(Shutdown::Write).unwrap();
    let mut line = String::new();
    BufReader::new(client).read_line(&mut line).unwrap();
    assert!(matches!(
        serde_json::from_str::<ServerMessage>(&line).unwrap(),
        ServerMessage::Exited
    ));
}

#[test]
fn messages_arrive_in_order_after_a_partial_write() {
    let (server, client) = stream_pair();
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut connection = Connection::new(server, &Readiness::default()).unwrap();
    let original = "x".repeat(8 * 1024 * 1024);
    connection
        .send(&ServerMessage::ClipboardWrite {
            text: original.clone(),
        })
        .unwrap();
    connection.flush().unwrap();
    assert!(connection.written > 0, "socket must block before reading");
    connection
        .send(&ServerMessage::ClipboardRead {
            id: 1,
            primary: false,
        })
        .unwrap();
    connection
        .send(&ServerMessage::ClipboardWrite {
            text: "next".into(),
        })
        .unwrap();
    let reader = thread::spawn(move || {
        BufReader::new(client)
            .lines()
            .map(|line| serde_json::from_str::<ServerMessage>(&line.unwrap()).unwrap())
            .collect::<Vec<_>>()
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while !connection.output.is_empty() {
        connection.flush().unwrap();
        assert!(Instant::now() < deadline, "client did not drain the output");
        thread::yield_now();
    }
    connection.stream.shutdown(Shutdown::Write).unwrap();
    let messages = reader.join().unwrap();
    assert_eq!(messages.len(), 3);
    assert!(matches!(&messages[0], ServerMessage::ClipboardWrite { text } if text == &original));
    assert!(matches!(
        &messages[1],
        ServerMessage::ClipboardRead {
            id: 1,
            primary: false
        }
    ));
    assert!(matches!(&messages[2], ServerMessage::ClipboardWrite { text } if text == "next"));
}

#[test]
fn shutdown_delivers_exited_after_socket_backpressure_clears() {
    let (server, client) = stream_pair();
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut connection = Connection::new(server, &Readiness::default()).unwrap();
    connection
        .send(&ServerMessage::ClipboardWrite {
            text: "x".repeat(8 * 1024 * 1024),
        })
        .unwrap();
    connection.flush().unwrap();
    assert!(
        !connection.output.is_empty(),
        "the peer must exert backpressure"
    );
    connection.send(&ServerMessage::Exited).unwrap();
    connection.close_after_flush();
    let mut connections = vec![connection];
    let mut state = ServerState::Draining {
        deadline: Instant::now() + Duration::from_secs(5),
    };
    state.drain(&mut connections);
    assert!(matches!(state, ServerState::Draining { .. }));
    let reader = thread::spawn(move || {
        BufReader::new(client)
            .lines()
            .map(|line| serde_json::from_str::<ServerMessage>(&line.unwrap()).unwrap())
            .collect::<Vec<_>>()
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while !matches!(state, ServerState::Stopped) {
        state.drain(&mut connections);
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    let messages = reader.join().unwrap();
    assert_eq!(messages.len(), 2);
    assert!(matches!(messages[1], ServerMessage::Exited));
}

#[test]
fn shutdown_stops_waiting_for_a_client_that_does_not_drain_output() {
    let (server, _client) = stream_pair();
    let mut connection = Connection::new(server, &Readiness::default()).unwrap();
    connection
        .send(&ServerMessage::ClipboardWrite {
            text: "x".repeat(8 * 1024 * 1024),
        })
        .unwrap();
    connection.send(&ServerMessage::Exited).unwrap();
    let mut connections = vec![connection];
    let mut state = ServerState::Draining {
        deadline: Instant::now(),
    };
    state.drain(&mut connections);
    assert!(matches!(state, ServerState::Stopped));
    assert!(connections.is_empty());
}

#[test]
fn reconnecting_recovers_unacknowledged_results_without_repeating_commands() {
    struct IdentityPlatform;
    impl Platform for IdentityPlatform {
        fn host_info(&self) -> zess_platform::HostInfo {
            panic!("unexpected host information request")
        }
        fn user_dirs(&self) -> Result<zess_platform::UserDirs> {
            panic!("unexpected user directory request")
        }
        fn current_dir(&self) -> std::io::Result<std::path::PathBuf> {
            panic!("unexpected current directory request")
        }
        fn current_exe(&self) -> std::io::Result<std::path::PathBuf> {
            panic!("unexpected executable request")
        }
        fn absolute_path(&self, path: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
            NativePlatform.absolute_path(path)
        }
        fn process_id(&self) -> u32 {
            4242
        }
        fn system_time(&self) -> std::time::SystemTime {
            std::time::UNIX_EPOCH + Duration::from_nanos(9000)
        }
    }
    struct RunningServer {
        root: std::path::PathBuf,
        socket: std::path::PathBuf,
        thread: Option<thread::JoinHandle<Result<()>>>,
    }
    impl Drop for RunningServer {
        fn drop(&mut self) {
            finish_test_server(&self.root, &self.socket, self.thread.take());
        }
    }
    fn send(stream: &mut UnixStream, message: &ClientMessage) {
        if matches!(
            message,
            ClientMessage::Attach { .. } | ClientMessage::Status | ClientMessage::Stop { .. }
        ) {
            framing::write(
                stream,
                &ClientMessage::Hello {
                    version: VersionInfo::new(zess_build::version()),
                },
            )
            .unwrap();
        }
        serde_json::to_writer(&mut *stream, message).unwrap();
        stream.write_all(b"\n").unwrap();
    }
    fn receive(reader: &mut BufReader<UnixStream>) -> ServerMessage {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0);
        let message = serde_json::from_str(&line).unwrap();
        if let ServerMessage::Hello { version } = message {
            assert_eq!(version, VersionInfo::new(zess_build::version()));
            receive(reader)
        } else {
            message
        }
    }
    fn receive_result(
        reader: &mut BufReader<UnixStream>,
        expected: RequestId,
        state: &mut SessionSnapshot,
    ) -> OperationResult {
        loop {
            match receive(reader) {
                ServerMessage::CommandResult {
                    request_id, result, ..
                } => {
                    assert_eq!(request_id, expected);
                    return result;
                }
                ServerMessage::Delta { delta, .. } => delta.apply(state),
                _ => {}
            }
        }
    }
    fn attach(
        socket: &std::path::Path,
    ) -> (
        UnixStream,
        BufReader<UnixStream>,
        ServerInstanceId,
        SessionId,
        SessionSnapshot,
    ) {
        let mut stream = UnixStream::connect(socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        send(
            &mut stream,
            &ClientMessage::Attach {
                expected_session: None,
                client_id: "command-reconnect".into(),
                width: 80,
                height: 24,
                initial_documents: false,
                files: Vec::new(),
            },
        );
        assert!(
            matches!(receive(&mut reader), ServerMessage::Attached { server_instance, context_epoch: 9000, .. } if server_instance.0 == "4242-9000")
        );
        let ServerMessage::Snapshot {
            server_instance,
            session_id,
            state,
            ..
        } = receive(&mut reader)
        else {
            panic!("attach must provide a semantic snapshot")
        };
        (stream, reader, server_instance, session_id, state)
    }
    let root = std::env::temp_dir().join(format!(
        "zess-command-reconnect-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&root).unwrap();
    let socket = root.join("server.sock");
    let workspace = root.clone();
    let server_socket = socket.clone();
    let handle = thread::spawn(move || {
        serve_with_platform(
            &zess_ipc::NativeLocalIpc,
            &SocketPath::from(server_socket),
            Session::new(workspace, &[], None)?,
            &IdentityPlatform,
            SessionLifetime::Retained,
        )
    });
    let server = RunningServer {
        root,
        socket,
        thread: Some(handle),
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    while !server.socket.exists() {
        assert!(Instant::now() < deadline);
        assert!(!server.thread.as_ref().unwrap().is_finished());
        thread::sleep(Duration::from_millis(10));
    }
    let mut status_stream = UnixStream::connect(&server.socket).unwrap();
    status_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    send(&mut status_stream, &ClientMessage::Status);
    assert!(
        matches!(receive(&mut BufReader::new(status_stream)), ServerMessage::Status { pid: 4242, server_instance, .. } if server_instance.0 == "4242-9000")
    );
    let (mut stream, mut reader, instance, session_id, before) = attach(&server.socket);
    assert_eq!(instance.0, "4242-9000");
    let request_id = RequestId(3);
    let command = ClientMessage::Command {
        request_id,
        server_instance: instance.clone(),
        action: focused_invocation(&before, "new"),
    };
    let mut current = before.clone();
    send(&mut stream, &command);
    let original_result = receive_result(&mut reader, request_id, &mut current);
    assert!(matches!(
        original_result,
        OperationResult::Completed {
            outcome: CommandOutcome::Applied,
            ..
        }
    ));

    let newer = RequestId(5);
    send(
        &mut stream,
        &ClientMessage::Command {
            request_id: newer,
            server_instance: instance.clone(),
            action: focused_invocation(&current, "new"),
        },
    );
    assert!(matches!(
        receive_result(&mut reader, newer, &mut current),
        OperationResult::Completed {
            outcome: CommandOutcome::Applied,
            ..
        }
    ));
    send(
        &mut stream,
        &ClientMessage::ResultAck {
            request_id: newer,
            server_instance: instance.clone(),
        },
    );
    send(
        &mut stream,
        &ClientMessage::ResultAck {
            request_id,
            server_instance: ServerInstanceId("another-instance".into()),
        },
    );
    send(&mut stream, &ClientMessage::Detach);
    let mut remaining = String::new();
    while reader.read_line(&mut remaining).unwrap() != 0 {
        remaining.clear();
    }
    drop(reader);
    drop(stream);
    let (mut stream, mut reader, reconnected_instance, reconnected_session, after) =
        attach(&server.socket);
    assert_eq!(reconnected_instance, instance);
    assert_eq!(reconnected_session, session_id);
    assert_ne!(after.views[0].buffer_id, before.views[0].buffer_id);
    assert!(
        matches!(receive(&mut reader), ServerMessage::CommandResult { request_id: received, result, .. }
        if received == request_id && result == original_result)
    );

    send(
        &mut stream,
        &ClientMessage::Command {
            request_id,
            server_instance: instance.clone(),
            action: focused_invocation(&after, "new"),
        },
    );
    assert!(
        matches!(receive(&mut reader), ServerMessage::CommandResult {
        request_id: received,
        result: OperationResult::Completed { outcome: CommandOutcome::Failed { error }, .. },
        ..
    } if received == request_id && error.message == "request ID already belongs to another command")
    );
    send(&mut stream, &command);
    assert!(
        matches!(receive(&mut reader), ServerMessage::CommandResult { request_id: received, result, .. }
        if received == request_id && result == original_result)
    );

    for request_id in [request_id, request_id, RequestId(7)] {
        send(
            &mut stream,
            &ClientMessage::ResultAck {
                request_id,
                server_instance: instance.clone(),
            },
        );
    }
    send(
        &mut stream,
        &ClientMessage::QueryOperation {
            request_id,
            server_instance: instance.clone(),
        },
    );
    assert!(
        matches!(receive(&mut reader), ServerMessage::CommandResult {
        request_id: received, result: OperationResult::Unknown, ..
    } if received == request_id)
    );

    send(&mut stream, &command);
    let skipped = RequestId(2);
    send(
        &mut stream,
        &ClientMessage::Command {
            request_id: skipped,
            server_instance: instance.clone(),
            action: focused_invocation(&after, "new"),
        },
    );
    for retired in [request_id, skipped] {
        assert!(
            matches!(receive(&mut reader), ServerMessage::CommandResult {
            request_id: received, result: OperationResult::Unknown, ..
        } if received == retired)
        );
    }
    send(
        &mut stream,
        &ClientMessage::Resync {
            session_id,
            state_revision: 0,
        },
    );
    let ServerMessage::Snapshot { mut state, .. } = receive(&mut reader) else {
        panic!("expected resync snapshot")
    };
    assert_eq!(
        state, after,
        "retired request IDs must not create another buffer"
    );
    send(
        &mut stream,
        &ClientMessage::Command {
            request_id: RequestId(6),
            server_instance: instance,
            action: focused_invocation(&state, "new"),
        },
    );
    assert!(matches!(
        receive_result(&mut reader, RequestId(6), &mut state),
        OperationResult::Completed {
            outcome: CommandOutcome::Applied,
            ..
        }
    ));
}
