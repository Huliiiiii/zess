use super::*;

#[test]
fn a_malformed_status_from_another_server_does_not_block_a_session_id() {
    let server = Server::new();
    let started = server.start();
    let broken = SocketPath::from(server.root.path().join("broken.sock"));
    let listener = NativeLocalIpc.bind(&broken).unwrap();
    listener.set_nonblocking(true).unwrap();
    let manager = server::SessionManager::new(
        Arc::new(NativeFileSystem),
        Arc::new(ScopedIpc {
            endpoint: broken,
            stale: server.endpoint.clone(),
            log: server.daemons.log.clone(),
        }),
        server.daemons.clone(),
        Arc::new(TestHost(server.root.path().to_owned())),
    );

    let done = AtomicBool::new(false);
    let (listed, unknown, selected) = thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(Ordering::Acquire) {
                let mut stream = match listener.accept() {
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) =>
                    {
                        thread::sleep(Duration::from_millis(1));
                        continue;
                    }
                    result => result.unwrap(),
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let frame = framing::read(&mut reader, 1024 * 1024).unwrap().unwrap();
                assert!(matches!(
                    framing::decode::<ClientMessage>(&frame).unwrap(),
                    ClientMessage::Status
                ));
                stream.write_all(b"not json\n").unwrap();
            }
        });
        let listed = manager.entries();
        let unknown = manager.resolve("missing-session");
        let selected = manager.resolve(&started.session_id.0);
        done.store(true, Ordering::Release);
        (listed, unknown, selected)
    });

    let list_error = listed.unwrap_err();
    assert_eq!(list_error.to_string(), "decode server management response");
    assert_eq!(unknown.err().unwrap().to_string(), list_error.to_string());
    let server::SessionTarget::Instance { endpoint, id } = selected.unwrap() else {
        panic!("a session ID must select the specific instance");
    };
    assert_eq!(endpoint.as_path(), server.endpoint.as_path());
    assert_eq!(id, started.session_id);
    assert_eq!(manager.inspect(&endpoint).unwrap().session_id, id);
}

#[test]
fn management_responses_can_arrive_across_poll_intervals() {
    let server = Server::new();
    let listener = NativeLocalIpc.bind(&server.endpoint).unwrap();
    let manager = server.manager.clone();
    let endpoint = server.endpoint.clone();
    let worker = thread::spawn(move || manager.inspect(&endpoint));
    let mut stream = listener.accept().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    zess_ipc::framing::read(
        &mut BufReader::new(stream.try_clone().unwrap()),
        1024 * 1024,
    )
    .unwrap()
    .unwrap();
    let response = zess_ipc::framing::encode(&zess_protocol::ServerMessage::Status {
        version: VersionInfo::new(zess_build::version()),
        session_id: zess_protocol::SessionId("fragmented-session".into()),
        name: None,
        server_instance: zess_protocol::ServerInstanceId("fragmented-instance".into()),
        state_revision: 5,
        pid: 42,
        workspace: server.workspace.to_string_lossy().into_owned(),
        attached: false,
        modified: false,
        pending: false,
        stop_for_replacement: false,
        prepare_restart: false,
    })
    .unwrap();
    let middle = response.len() / 2;
    stream.write_all(&response[..middle]).unwrap();
    thread::sleep(Duration::from_millis(120));
    stream.write_all(&response[middle..]).unwrap();
    let info = worker.join().unwrap().unwrap();
    assert_eq!(info.session_id.0, "fragmented-session");
    assert_eq!(info.pid, 42);
    assert_eq!(info.workspace, server.workspace.to_string_lossy());
}

#[test]
fn discovery_skips_a_server_that_closes_before_its_status_response() {
    let server = Server::new();
    let listener = NativeLocalIpc.bind(&server.endpoint).unwrap();
    let manager = server.manager.clone();
    let worker = thread::spawn(move || manager.entries());
    let stream = listener.accept().unwrap();
    zess_ipc::framing::read(
        &mut BufReader::new(stream.try_clone().unwrap()),
        1024 * 1024,
    )
    .unwrap()
    .unwrap();
    drop(listener);
    drop(stream);
    assert!(worker.join().unwrap().unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn discovery_skips_a_socket_left_by_a_dead_server() {
    use std::io::Read;

    let server = Server::new();
    let listener = std::os::unix::net::UnixListener::bind(server.endpoint.as_path()).unwrap();
    let manager = server.manager.clone();
    let worker = thread::spawn(move || manager.entries());
    let (mut stream, _) = listener.accept().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    // Leave part of the request unread so closing the connection can reset it.
    stream.read_exact(&mut [0]).unwrap();
    drop(listener);

    // A concurrently spawned daemon can briefly inherit the listener before exec.
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match NativeLocalIpc.connect(&server.endpoint) {
            Ok(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => break,
            _ => panic!("listener did not stop accepting connections"),
        }
    }
    drop(stream);

    assert!(worker.join().unwrap().unwrap().is_empty());
    let (stream, session) = server
        .manager
        .open_workspace(
            &server.workspace,
            &server.endpoint,
            Some(&server.config),
            &[],
        )
        .unwrap();
    assert_eq!(Path::new(&session.endpoint), server.endpoint.as_path());
    drop(stream);
    assert!(wait_for_endpoint_removal(&server.endpoint));
}

#[test]
fn discovery_reports_a_live_server_that_closes_without_a_status_response() {
    let server = Server::new();
    let listener = NativeLocalIpc.bind(&server.endpoint).unwrap();
    let manager = server.manager.clone();
    let worker = thread::spawn(move || manager.entries());
    let stream = listener.accept().unwrap();
    zess_ipc::framing::read(
        &mut BufReader::new(stream.try_clone().unwrap()),
        1024 * 1024,
    )
    .unwrap()
    .unwrap();
    drop(stream);
    let error = worker.join().unwrap().unwrap_err();
    assert!(
        error
            .to_string()
            .contains("did not return a management response")
    );
}

#[test]
fn discovery_reports_an_incomplete_status_response() {
    let server = Server::new();
    let listener = NativeLocalIpc.bind(&server.endpoint).unwrap();
    let manager = server.manager.clone();
    let worker = thread::spawn(move || manager.entries());
    let mut stream = listener.accept().unwrap();
    zess_ipc::framing::read(
        &mut BufReader::new(stream.try_clone().unwrap()),
        1024 * 1024,
    )
    .unwrap()
    .unwrap();
    stream.write_all(b"{\"type\":").unwrap();
    drop(listener);
    drop(stream);
    let error = worker.join().unwrap().unwrap_err();
    assert!(error.to_string().contains("incomplete management response"));
}

#[cfg(target_os = "linux")]
#[test]
fn discovery_reports_a_connection_reset_after_a_partial_status_response() -> Result<()> {
    use std::io::Read;

    let server = Server::new();
    let listener = NativeLocalIpc.bind(&server.endpoint)?;
    let manager = server.manager.clone();
    let worker = thread::spawn(move || manager.entries());
    let mut stream = listener.accept_timeout(Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    // Closing a Unix stream with unread request bytes resets the Linux peer.
    stream.read_exact(&mut [0])?;
    stream.write_all(b"{\"type\":")?;
    drop(listener);
    drop(stream);

    let error = worker.join().unwrap().unwrap_err();
    assert!(error.to_string().contains("incomplete management response"));
    assert_eq!(
        error.downcast_ref::<io::Error>().map(io::Error::kind),
        Some(io::ErrorKind::ConnectionReset)
    );
    Ok(())
}
