use super::*;

#[test]
fn cancelling_session_creation_before_it_starts_does_not_spawn_a_daemon() {
    let server = Server::new();
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let manager = server.manager.clone().with_cancellation(cancellation);
    let error = manager
        .open_workspace(
            &server.workspace,
            &server.endpoint,
            Some(&server.config),
            &[],
        )
        .err()
        .expect("a cancelled workspace open succeeded");
    assert_eq!(error.to_string(), "operation was cancelled");
    assert_eq!(server.daemons.spawns.load(Ordering::Relaxed), 0);
}

#[cfg(target_os = "linux")]
#[test]
fn cancelling_named_session_startup_reaps_the_spawned_daemon() {
    let server = Server::new();
    let cancellation = CancellationToken::new();
    let (send_pid, pid) = std::sync::mpsc::channel();
    *server.daemons.cancel_after_spawn.lock().unwrap() = Some((cancellation.clone(), send_pid));
    let manager = server.manager.clone().with_cancellation(cancellation);
    let error = manager
        .create(&server.workspace, Some(&server.config), &[], Some("review"))
        .unwrap_err();
    assert_eq!(error.to_string(), "operation was cancelled");
    assert!(!PathBuf::from(format!("/proc/{}", pid.try_recv().unwrap())).exists());
    let endpoint = server
        .endpoint
        .as_path()
        .with_file_name(format!("{}.sock", ServerId::for_name("review")));
    assert!(!SocketPath::from(endpoint).is_present().unwrap());
}

#[test]
fn cancelling_a_force_stop_wait_does_not_signal_the_daemon() {
    let server = Server::new();
    let listener = NativeLocalIpc.bind(&server.endpoint).unwrap();
    let cancellation = CancellationToken::new();
    let manager = server
        .manager
        .clone()
        .with_cancellation(cancellation.clone());
    let endpoint = server.endpoint.clone();
    let (sender, result) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || sender.send(manager.stop(&endpoint, true)).unwrap());
    let stream = listener.accept().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let mut reader = BufReader::new(stream);
    let request = zess_ipc::framing::read(&mut reader, 1024 * 1024)
        .unwrap()
        .unwrap();
    assert!(matches!(
        zess_ipc::framing::decode::<zess_protocol::ClientMessage>(&request).unwrap(),
        zess_protocol::ClientMessage::Hello { .. }
    ));
    cancellation.cancel();
    let error = result
        .recv_timeout(Duration::from_secs(1))
        .expect("management response wait did not observe cancellation")
        .unwrap_err();
    assert_eq!(error.to_string(), "operation was cancelled");
    assert_eq!(server.daemons.stops.load(Ordering::Relaxed), 0);
    worker.join().unwrap();
}
