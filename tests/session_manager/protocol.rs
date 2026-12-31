use super::*;

#[test]
fn an_unknown_management_contract_does_not_start_another_session() {
    let server = Server::new();
    let build_id = zess_build::BUILD_VERSION.map_or_else(
        || zess_build::development_version(Path::new(env!("CARGO_BIN_EXE_zess"))).unwrap(),
        str::to_owned,
    );
    let listener = NativeLocalIpc.bind(&server.endpoint).unwrap();
    let manager = server.manager.clone();
    let workspace = server.workspace.clone();
    let endpoint = server.endpoint.clone();
    let worker = thread::spawn(move || manager.open_workspace(&workspace, &endpoint, None, &[]));
    for _ in 0..2 {
        let mut stream = listener.accept_timeout(Duration::from_secs(3)).unwrap();
        let request = framing::read(&mut BufReader::new(stream.try_clone().unwrap()), 1024)
            .unwrap()
            .unwrap();
        assert!(matches!(
            framing::decode::<ClientMessage>(&request).unwrap(),
            ClientMessage::Status
        ));
        framing::write(
            &mut stream,
            &ServerMessage::Status {
                version: VersionInfo {
                    protocol_version: PROTOCOL_VERSION + 1,
                    build_id: build_id.clone(),
                },
                session_id: zess_protocol::SessionId("old".into()),
                name: None,
                server_instance: zess_protocol::ServerInstanceId("old-instance".into()),
                state_revision: 0,
                pid: 123,
                workspace: server.workspace.to_string_lossy().into_owned(),
                attached: false,
                modified: true,
                pending: false,
                stop_for_replacement: false,
                prepare_restart: false,
            },
        )
        .unwrap();
    }
    let error = worker
        .join()
        .unwrap()
        .err()
        .expect("a mismatched session was opened");
    let error = error.into_cause();
    let mismatch = error.downcast_ref::<ProtocolMismatch>().unwrap();
    assert_eq!(mismatch.expected.protocol_version, PROTOCOL_VERSION);
    assert_eq!(mismatch.actual.protocol_version, PROTOCOL_VERSION + 1);
    assert_eq!(mismatch.expected.build_id, build_id);
    assert_eq!(mismatch.actual.build_id, build_id);
    assert_eq!(server.daemons.spawns.load(Ordering::Relaxed), 0);
}

#[test]
fn an_incompatible_session_does_not_block_another_workspace() {
    let server = Server::new();
    let other = server.root.path().join("other");
    std::fs::create_dir(&other).unwrap();
    let new_endpoint = SocketPath::from(server.root.path().join("new.sock"));
    let listener = NativeLocalIpc.bind(&server.endpoint).unwrap();
    let old_workspace = server.workspace.clone();
    let fixture = thread::spawn(move || {
        let mut stream = listener.accept().unwrap();
        let request = zess_ipc::framing::read(
            &mut BufReader::new(stream.try_clone().unwrap()),
            1024 * 1024,
        )
        .unwrap()
        .unwrap();
        assert!(matches!(
            zess_ipc::framing::decode::<zess_protocol::ClientMessage>(&request).unwrap(),
            zess_protocol::ClientMessage::Status
        ));
        stream
            .write_all(
                &zess_ipc::framing::encode(&zess_protocol::ServerMessage::Status {
                    version: VersionInfo {
                        protocol_version: 0,
                        build_id: "older-build".into(),
                    },
                    session_id: zess_protocol::SessionId("old".into()),
                    name: None,
                    server_instance: zess_protocol::ServerInstanceId("old-instance".into()),
                    state_revision: 0,
                    pid: 123,
                    workspace: old_workspace.to_string_lossy().into_owned(),
                    attached: false,
                    modified: true,
                    pending: false,
                    stop_for_replacement: false,
                    prepare_restart: false,
                })
                .unwrap(),
            )
            .unwrap();
    });
    let (stream, info) = server
        .manager
        .open_workspace(&other, &new_endpoint, Some(&server.config), &[])
        .unwrap();
    fixture.join().unwrap();
    assert_eq!(Path::new(&info.workspace), other.canonicalize().unwrap());
    assert_eq!(info.version.protocol_version, PROTOCOL_VERSION);
    assert_eq!(server.daemons.spawns.load(Ordering::Relaxed), 1);
    drop(stream);
    assert!(wait_for_endpoint_removal(&new_endpoint));
}

#[test]
fn multiple_sessions_remain_visible_when_one_has_an_incompatible_protocol() {
    let server = Server::new();
    let endpoints = [
        server.endpoint.clone(),
        SocketPath::from(server.root.path().join("unreachable.sock")),
    ];
    let mut fixtures = Vec::new();
    for (index, endpoint) in endpoints.iter().enumerate() {
        let listener = NativeLocalIpc.bind(endpoint).unwrap();
        let workspace = server.workspace.clone();
        fixtures.push(thread::spawn(move || {
            for _ in 0..2 {
                let mut stream = listener.accept().unwrap();
                zess_ipc::framing::read(
                    &mut BufReader::new(stream.try_clone().unwrap()),
                    1024 * 1024,
                )
                .unwrap()
                .unwrap();
                stream
                    .write_all(
                        &zess_ipc::framing::encode(&zess_protocol::ServerMessage::Status {
                            version: if index == 0 {
                                VersionInfo {
                                    protocol_version: 0,
                                    build_id: "older-build".into(),
                                }
                            } else {
                                VersionInfo::new(zess_build::version())
                            },
                            session_id: zess_protocol::SessionId(format!("session-{index}")),
                            name: Some(format!("session-{index}")),
                            server_instance: zess_protocol::ServerInstanceId(format!(
                                "instance-{index}"
                            )),
                            state_revision: 0,
                            pid: 123,
                            workspace: workspace.to_string_lossy().into_owned(),
                            attached: false,
                            modified: false,
                            pending: false,
                            stop_for_replacement: false,
                            prepare_restart: false,
                        })
                        .unwrap(),
                    )
                    .unwrap();
            }
        }));
    }
    let sessions = server
        .manager
        .workspace_sessions(&server.workspace)
        .unwrap();
    assert_eq!(sessions.len(), 2);
    assert!(
        sessions
            .iter()
            .any(|session| session.version.protocol_version == 0
                && session.version.build_id == "older-build")
    );
    let error = server
        .manager
        .open_workspace(&server.workspace, &server.endpoint, None, &[])
        .err()
        .expect("opening a workspace with multiple sessions succeeded");
    assert!(error.to_string().contains("multiple sessions"));
    assert_eq!(server.daemons.spawns.load(Ordering::Relaxed), 0);
    for fixture in fixtures {
        fixture.join().unwrap();
    }
}
