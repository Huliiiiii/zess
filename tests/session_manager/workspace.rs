use super::*;

fn receive_server_message(reader: &mut BufReader<Stream>) -> ServerMessage {
    let frame = framing::read(reader, 1024 * 1024).unwrap().unwrap();
    framing::decode(&frame).unwrap()
}

fn attach_to_pending_session(mut stream: Stream, info: &server::SessionInfo) -> BufReader<Stream> {
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    framing::write(
        &mut stream,
        &ClientMessage::Hello {
            version: info.version.clone(),
        },
    )
    .unwrap();

    let mut reader = BufReader::new(stream);
    assert!(matches!(
        receive_server_message(&mut reader),
        ServerMessage::Hello { version } if version == info.version
    ));
    framing::write(
        reader.get_mut(),
        &ClientMessage::Attach {
            expected_session: Some(info.session_id.clone()),
            client_id: "test-terminal".into(),
            width: 80,
            height: 24,
            files: Vec::new(),
            initial_documents: false,
        },
    )
    .unwrap();
    assert!(matches!(
        receive_server_message(&mut reader),
        ServerMessage::AttachPending
    ));
    assert!(matches!(
        receive_server_message(&mut reader),
        ServerMessage::Attached { server_instance, .. } if server_instance == info.server_instance
    ));
    assert!(matches!(
        receive_server_message(&mut reader),
        ServerMessage::Snapshot { session_id, .. } if session_id == info.session_id
    ));
    reader
}

#[test]
fn workspace_session_creation_uses_the_configured_endpoint_and_log_path() {
    let server = Server::new();
    let created = server
        .manager
        .create(&server.workspace.join("."), Some(&server.config), &[], None)
        .unwrap();
    assert_eq!(Path::new(&created.endpoint), server.endpoint.as_path());
    assert_eq!(Path::new(&created.workspace), server.workspace);
    assert!(server.daemons.log.is_file());
}

#[test]
fn workspace_open_reports_the_initial_file_error_from_the_daemon() {
    let server = Server::new();
    let invalid = server.workspace.join("invalid.txt");
    std::fs::write(&invalid, [0xff]).unwrap();

    let error = server
        .manager
        .open_workspace(
            &server.workspace,
            &server.endpoint,
            Some(&server.config),
            &[invalid],
        )
        .err()
        .expect("a daemon with an unreadable initial file reported readiness");
    let error = error.into_cause();
    let mut causes = error.chain();
    let startup = causes.next().unwrap();
    let open_file = causes.next().unwrap();
    let decoding = causes.last().unwrap();
    assert!(
        startup.to_string().contains("server startup failed"),
        "{error:#}"
    );
    assert!(open_file.to_string().contains("invalid.txt"), "{error:#}");
    assert!(decoding.to_string().contains("invalid utf-8"), "{error:#}");
    assert!(!server.endpoint.is_present().unwrap());
}

#[test]
fn explicit_stop_disconnects_a_clean_terminal_on_the_same_edit_protocol() {
    let server = Server::new();
    let (stream, info) = server
        .manager
        .open_workspace(
            &server.workspace,
            &server.endpoint,
            Some(&server.config),
            &[],
        )
        .unwrap();
    let mut reader = attach_to_pending_session(stream, &info);
    framing::write(reader.get_mut(), &ClientMessage::ConfirmAttach).unwrap();
    assert!(matches!(
        receive_server_message(&mut reader),
        ServerMessage::AttachConfirmed
    ));
    assert!(server.manager.inspect(&server.endpoint).unwrap().attached);
    server.manager.stop(&server.endpoint, false).unwrap();
    assert!(!server.endpoint.is_present().unwrap());
}

#[test]
fn forced_stop_and_restart_preserve_a_session_awaiting_first_attach() {
    let server = Server::new();
    let (stream, info) = server
        .manager
        .open_workspace(
            &server.workspace,
            &server.endpoint,
            Some(&server.config),
            &[],
        )
        .unwrap();
    assert!(server.manager.stop(&server.endpoint, true).is_err());
    assert!(
        server
            .manager
            .restart(
                &server.endpoint,
                Some(&server.workspace),
                Some(&server.config),
                true
            )
            .is_err()
    );
    let reader = attach_to_pending_session(stream, &info);
    drop(reader);
    assert!(wait_for_endpoint_removal(&server.endpoint));
}

#[test]
fn retrying_after_an_interrupted_first_attach_opens_a_new_session() {
    let server = Server::new();
    let (stream, interrupted) = server
        .manager
        .open_workspace(
            &server.workspace,
            &server.endpoint,
            Some(&server.config),
            &[],
        )
        .unwrap();
    #[cfg(any(target_os = "linux", windows))]
    let process = server.manager.watch(&stream).unwrap();
    let reader = attach_to_pending_session(stream, &interrupted);
    assert!(server.manager.entries().unwrap().is_empty());

    let mut contender = BufReader::new(Stream::connect(&server.endpoint).unwrap());
    contender
        .get_mut()
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    framing::write(
        contender.get_mut(),
        &ClientMessage::Hello {
            version: interrupted.version.clone(),
        },
    )
    .unwrap();
    assert!(matches!(
        receive_server_message(&mut contender),
        ServerMessage::Hello { .. }
    ));
    framing::write(
        contender.get_mut(),
        &ClientMessage::Attach {
            expected_session: Some(interrupted.session_id.clone()),
            client_id: "test-terminal".into(),
            width: 80,
            height: 24,
            files: Vec::new(),
            initial_documents: false,
        },
    )
    .unwrap();
    assert!(matches!(
        receive_server_message(&mut contender),
        ServerMessage::Rejected { reason } if reason.contains("first terminal attachment")
    ));
    assert!(server.manager.entries().unwrap().is_empty());

    drop(reader);
    #[cfg(any(target_os = "linux", windows))]
    assert!(
        process.wait(Duration::from_secs(3)).unwrap(),
        "the interrupted session's daemon did not exit"
    );
    assert!(
        wait_for_endpoint_removal(&server.endpoint),
        "the interrupted session's endpoint remained present"
    );

    let (stream, retried) = server
        .manager
        .open_workspace(
            &server.workspace,
            &server.endpoint,
            Some(&server.config),
            &[],
        )
        .unwrap();
    assert_ne!(retried.session_id, interrupted.session_id);
    let mut reader = attach_to_pending_session(stream, &retried);
    framing::write(reader.get_mut(), &ClientMessage::ConfirmAttach).unwrap();
    assert!(matches!(
        receive_server_message(&mut reader),
        ServerMessage::AttachConfirmed
    ));
    drop(reader);

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let entries = server.manager.entries().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].session_id, retried.session_id);
        if !entries[0].attached {
            break;
        }
        assert!(Instant::now() < deadline, "the terminal stayed attached");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn opening_a_workspace_reuses_its_existing_session() {
    let server = Server::new();
    let started = server.start();
    assert_ne!(started.session_id.0, "");
    assert_ne!(started.server_instance.0, "");
    let (_stream, reused) = server
        .manager
        .open_workspace(
            &server.workspace,
            &SocketPath::from(server.root.path().join("another.sock")),
            Some(&server.config),
            &[],
        )
        .unwrap();
    assert_eq!(reused.session_id, started.session_id);
    assert_eq!(reused.pid, started.pid);
    assert_eq!(server.daemons.spawns.load(Ordering::Relaxed), 1);
    let entries = server.manager.entries().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].session_id, started.session_id);
}

#[cfg(unix)]
#[test]
fn workspace_lookup_resolves_symbolic_links() {
    let server = Server::new();
    let started = server.start();
    let link = server.root.path().join("alias");
    std::os::unix::fs::symlink(&server.workspace, &link).unwrap();
    let sessions = server.manager.workspace_sessions(&link).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].session_id, started.session_id);
}
