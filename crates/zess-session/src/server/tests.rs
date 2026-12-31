mod clipboard;
mod lifecycle;

use std::fs;
use std::io::{BufRead, BufReader};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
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
        document: None,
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

struct Server {
    root: PathBuf,
    socket: PathBuf,
    thread: Option<thread::JoinHandle<Result<()>>>,
}

impl Server {
    fn spawn(
        name: &str,
        run: impl FnOnce(PathBuf, PathBuf) -> Result<()> + Send + 'static,
    ) -> Self {
        let root = std::env::temp_dir().join(format!(
            "zess-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        let socket = root.join("server.sock");
        let (workspace, endpoint) = (root.clone(), socket.clone());
        let server = Self {
            root,
            socket,
            thread: Some(thread::spawn(move || run(workspace, endpoint))),
        };
        let deadline = Instant::now() + Duration::from_secs(15);
        while !server.socket.exists() {
            assert!(!server.thread.as_ref().unwrap().is_finished());
            assert!(
                Instant::now() < deadline,
                "the test server should listen before the deadline"
            );
            thread::sleep(Duration::from_millis(10));
        }
        server
    }

    fn connect(&self) -> (UnixStream, BufReader<UnixStream>) {
        let stream = UnixStream::connect(&self.socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let reader = BufReader::new(stream.try_clone().unwrap());
        (stream, reader)
    }

    fn attach(&self, client_id: &str, options: AttachOptions) -> AttachedClient {
        let (mut stream, mut reader) = self.connect();
        hello(&mut stream, &mut reader);
        framing::write(
            &mut stream,
            &ClientMessage::Attach {
                expected_session: options.expected_session,
                client_id: client_id.into(),
                width: options.size.0,
                height: options.size.1,
                initial_documents: options.initial_documents,
                files: options.files,
            },
        )
        .unwrap();
        let ServerMessage::Attached {
            server_instance,
            context_epoch,
            workspace_view,
            documents,
        } = receive(&mut reader)
        else {
            panic!("the server should confirm the attachment");
        };
        let ServerMessage::Snapshot {
            session_id,
            server_instance: snapshot_instance,
            state_revision,
            state,
            ..
        } = receive(&mut reader)
        else {
            panic!("attachment should provide a semantic snapshot");
        };
        assert_eq!(snapshot_instance, server_instance);
        AttachedClient {
            stream,
            reader,
            server_instance,
            context_epoch,
            workspace_view,
            documents,
            session_id,
            state_revision,
            state,
        }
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
        finish_test_server(&self.root, &self.socket, self.thread.take());
    }
}

struct AttachOptions {
    expected_session: Option<SessionId>,
    size: (u16, u16),
    files: Vec<String>,
    initial_documents: bool,
}

impl Default for AttachOptions {
    fn default() -> Self {
        Self {
            expected_session: None,
            size: (80, 24),
            files: Vec::new(),
            initial_documents: false,
        }
    }
}

struct AttachedClient {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
    server_instance: ServerInstanceId,
    context_epoch: u64,
    workspace_view: Option<WorkspaceView>,
    documents: Vec<zess_protocol::document::DocumentSnapshot>,
    session_id: SessionId,
    state_revision: u64,
    state: SessionSnapshot,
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

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The reconnect sequence compares outcomes before and after acknowledgment and retry on the same server instance to detect repeated commands."
)]
fn reconnecting_recovers_unacknowledged_results_without_repeating_commands() {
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
    let server = Server::spawn("command-reconnect", |workspace, endpoint| {
        serve_with_platform(
            &zess_ipc::NativeLocalIpc,
            &SocketPath::from(endpoint),
            Session::new(workspace, &[], None)?,
            &IdentityPlatform,
            SessionLifetime::Retained,
        )
    });
    assert!(
        matches!(server.status(), ServerMessage::Status { pid: 4242, server_instance, .. } if server_instance.0 == "4242-9000")
    );
    let AttachedClient {
        mut stream,
        mut reader,
        server_instance: instance,
        session_id,
        context_epoch,
        state: before,
        ..
    } = server.attach("command-reconnect", AttachOptions::default());
    assert_eq!(context_epoch, 9000);
    assert_eq!(instance.0, "4242-9000");
    let request_id = RequestId(3);
    let command = ClientMessage::Command {
        request_id,
        server_instance: instance.clone(),
        action: focused_invocation(&before, "new"),
    };
    let mut current = before.clone();
    framing::write(&mut stream, &command).unwrap();
    let original_result = receive_result(&mut reader, request_id, &mut current);
    assert!(matches!(
        original_result,
        OperationResult::Completed {
            outcome: CommandOutcome::Applied,
            ..
        }
    ));

    let newer = RequestId(5);
    framing::write(
        &mut stream,
        &ClientMessage::Command {
            request_id: newer,
            server_instance: instance.clone(),
            action: focused_invocation(&current, "new"),
        },
    )
    .unwrap();
    assert!(matches!(
        receive_result(&mut reader, newer, &mut current),
        OperationResult::Completed {
            outcome: CommandOutcome::Applied,
            ..
        }
    ));
    framing::write(
        &mut stream,
        &ClientMessage::ResultAck {
            request_id: newer,
            server_instance: instance.clone(),
        },
    )
    .unwrap();
    framing::write(
        &mut stream,
        &ClientMessage::ResultAck {
            request_id,
            server_instance: ServerInstanceId("another-instance".into()),
        },
    )
    .unwrap();
    framing::write(&mut stream, &ClientMessage::Detach).unwrap();
    let mut remaining = String::new();
    while reader.read_line(&mut remaining).unwrap() != 0 {
        remaining.clear();
    }
    drop(reader);
    drop(stream);
    let AttachedClient {
        mut stream,
        mut reader,
        server_instance: reconnected_instance,
        session_id: reconnected_session,
        context_epoch,
        state: after,
        ..
    } = server.attach("command-reconnect", AttachOptions::default());
    assert_eq!(context_epoch, 9000);
    assert_eq!(reconnected_instance, instance);
    assert_eq!(reconnected_session, session_id);
    assert_ne!(after.views[0].buffer_id, before.views[0].buffer_id);
    assert!(
        matches!(receive(&mut reader), ServerMessage::CommandResult { request_id: received, result, .. }
        if received == request_id && result == original_result)
    );

    framing::write(
        &mut stream,
        &ClientMessage::Command {
            request_id,
            server_instance: instance.clone(),
            action: focused_invocation(&after, "new"),
        },
    )
    .unwrap();
    assert!(
        matches!(receive(&mut reader), ServerMessage::CommandResult {
        request_id: received,
        result: OperationResult::Completed { outcome: CommandOutcome::Failed { .. }, .. },
        ..
    } if received == request_id)
    );
    framing::write(&mut stream, &command).unwrap();
    assert!(
        matches!(receive(&mut reader), ServerMessage::CommandResult { request_id: received, result, .. }
        if received == request_id && result == original_result)
    );

    for request_id in [request_id, request_id, RequestId(7)] {
        framing::write(
            &mut stream,
            &ClientMessage::ResultAck {
                request_id,
                server_instance: instance.clone(),
            },
        )
        .unwrap();
    }
    framing::write(
        &mut stream,
        &ClientMessage::QueryOperation {
            request_id,
            server_instance: instance.clone(),
        },
    )
    .unwrap();
    assert!(
        matches!(receive(&mut reader), ServerMessage::CommandResult {
        request_id: received, result: OperationResult::Unknown, ..
    } if received == request_id)
    );

    framing::write(&mut stream, &command).unwrap();
    let skipped = RequestId(2);
    framing::write(
        &mut stream,
        &ClientMessage::Command {
            request_id: skipped,
            server_instance: instance.clone(),
            action: focused_invocation(&after, "new"),
        },
    )
    .unwrap();
    for retired in [request_id, skipped] {
        assert!(
            matches!(receive(&mut reader), ServerMessage::CommandResult {
            request_id: received, result: OperationResult::Unknown, ..
        } if received == retired)
        );
    }
    framing::write(
        &mut stream,
        &ClientMessage::Resync {
            session_id,
            state_revision: 0,
        },
    )
    .unwrap();
    let ServerMessage::Snapshot { mut state, .. } = receive(&mut reader) else {
        panic!("expected resync snapshot")
    };
    assert_eq!(
        state, after,
        "retired request IDs must not create another buffer"
    );
    framing::write(
        &mut stream,
        &ClientMessage::Command {
            request_id: RequestId(6),
            server_instance: instance,
            action: focused_invocation(&state, "new"),
        },
    )
    .unwrap();
    assert!(matches!(
        receive_result(&mut reader, RequestId(6), &mut state),
        OperationResult::Completed {
            outcome: CommandOutcome::Applied,
            ..
        }
    ));
}
