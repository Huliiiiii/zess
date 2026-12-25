use std::process::{Command, Stdio};

use zess_remote::{
    ProxyHandshake, ProxyOperation, ProxyRequest, SessionOpening, read_request, write_request,
};

use super::*;

#[expect(
    clippy::too_many_lines,
    reason = "The legacy fixture serves status, guard attachment, quit, and exit in wire order while checking the same session and protected instance."
)]
fn serve_legacy_replacement(listener: Listener, protocol: u32, workspace: &Path) -> Result<()> {
    use serde_json::{Value, json};

    let accept = || -> Result<BufReader<Stream>> {
        let timeout = Duration::from_secs(3);
        let stream = listener.accept_timeout(timeout)?;
        stream.set_read_timeout(Some(timeout))?;
        Ok(BufReader::new(stream))
    };
    let request = |stream: &mut BufReader<Stream>| -> Result<Value> {
        let frame = framing::read(stream, 1024)?.expect("legacy management request");
        Ok(serde_json::from_slice(&frame)?)
    };
    let mut status = accept()?;
    assert_eq!(request(&mut status)?, json!({"type": "status"}));
    framing::write(
        status.get_mut(),
        &json!({
            "type": "status",
            "protocol_version": protocol,
            "build_id": "legacy-build",
            "session_id": "legacy-session",
            "name": "legacy",
            "server_instance": "legacy-instance",
            "state_revision": 0,
            "pid": std::process::id(),
            "workspace": workspace,
            "attached": false,
            "modified": false,
            "pending": false,
        }),
    )?;
    drop(status);

    let mut guard = accept()?;
    let mut management = if protocol == 6 { Some(accept()?) } else { None };
    for stream in management.iter_mut().chain([&mut guard]) {
        let hello = request(stream)?;
        assert_eq!(hello["type"], "hello");
        assert_eq!(hello["protocol_version"], protocol);
        framing::write(
            stream.get_mut(),
            &json!({"type": "hello", "protocol_version": protocol, "build_id": "legacy-build"}),
        )?;
    }
    let attach = request(&mut guard)?;
    assert_eq!(attach["type"], "attach");
    assert_eq!(attach["expected_session"], "legacy-session");
    framing::write(
        guard.get_mut(),
        &json!({"type": "attached", "server_instance": "legacy-instance", "context_epoch": 0}),
    )?;
    if let Some(mut management) = management {
        assert_eq!(
            request(&mut management)?,
            json!({"type": "stop", "force": false})
        );
        framing::write(management.get_mut(), &json!({"type": "exited"}))?;
    } else {
        framing::write(
            guard.get_mut(),
            &json!({
                "type": "snapshot",
                "session_id": "legacy-session",
                "server_instance": "legacy-instance",
                "state": {
                    "focused_view": 42,
                    "views": [{"view_id": 42, "buffer_id": 15}],
                },
            }),
        )?;
        let quit = request(&mut guard)?;
        assert_eq!(quit["server_instance"], "legacy-instance");
        assert_eq!(
            quit["action"],
            json!({
                "kind": "request",
                "target": {"kind": "view", "view_id": 42, "buffer_id": 15},
                "request": {"type": "action", "name": "quit", "argument": null},
            })
        );
        framing::write(
            guard.get_mut(),
            &json!({
                "type": "delta",
                "delta": {"client_actions": [{
                    "id": 73,
                    "kind": {"kind": "close", "buffer_id": 15, "force": false},
                }]},
            }),
        )?;
        framing::write(
            guard.get_mut(),
            &json!({
                "type": "command_result",
                "request_id": quit["request_id"],
                "result": {"status": "completed", "outcome": {"kind": "applied"}},
            }),
        )?;
        let exit = request(&mut guard)?;
        assert_eq!(exit["server_instance"], "legacy-instance");
        assert_eq!(
            exit["action"],
            json!({"kind": "client_exit", "action_id": 73, "buffer_id": 15})
        );
        framing::write(
            guard.get_mut(),
            &json!({"type": "detached", "disposition": "stopping"}),
        )?;
    }
    drop(listener);
    Ok(())
}

fn serve_managed_session(
    listener: Listener,
    workspace: &Path,
    force: bool,
    protocol: u32,
) -> Result<()> {
    use serde_json::{Value, json};

    let accept = || -> Result<BufReader<Stream>> {
        let timeout = Duration::from_secs(3);
        let stream = listener.accept_timeout(timeout)?;
        stream.set_read_timeout(Some(timeout))?;
        Ok(BufReader::new(stream))
    };
    let (mut management, request) = loop {
        let mut stream = accept()?;
        let frame = framing::read(&mut stream, 1024)?.expect("the manager must send a request");
        let request = framing::decode::<Value>(&frame)?;
        if request != json!({"type": "status"}) {
            break (stream, request);
        }
        framing::write(
            stream.get_mut(),
            &json!({
                "type": "status",
                "protocol_version": protocol,
                "build_id": "newer-build",
                "session_id": "newer-session",
                "name": "newer",
                "server_instance": "newer-instance",
                "state_revision": 0,
                "pid": std::process::id(),
                "workspace": workspace,
                "attached": force,
                "modified": force,
                "pending": false,
                "stop_for_replacement": true,
            }),
        )?;
    };
    assert_eq!(
        request,
        json!({
            "type": "stop_for_replacement",
            "expected_session": "newer-session",
            "expected_instance": "newer-instance",
            "force": force,
        }),
    );
    framing::write(management.get_mut(), &json!({"type": "exited"}))?;
    drop(listener);
    Ok(())
}

// The proxy waits for its peer process to exit before starting the replacement.
fn check_automatic_replacement(protocol: u32, name: &str) -> Result<()> {
    if let Some(root) = std::env::var_os("ZESS_TEST_REPLACEMENT_ROOT") {
        if std::env::var("ZESS_TEST_REPLACEMENT_PROTOCOL")?.parse::<u32>()? != protocol {
            return Ok(());
        }
        let root = PathBuf::from(root);
        let endpoint = SocketPath::from(root.join("zess/run/0123456789abcdef.sock"));
        let listener = NativeLocalIpc.bind(&endpoint)?;
        std::fs::write(root.join("ready"), [])?;
        let workspace = root.join("workspace").canonicalize()?;
        return if protocol > PROTOCOL_VERSION {
            serve_managed_session(listener, &workspace, false, protocol)
        } else {
            serve_legacy_replacement(listener, protocol, &workspace)
        };
    }

    let mut server = Server::new();
    let root = server.root.path();
    std::fs::create_dir_all(root.join("zess/run"))?;
    server.endpoint = SocketPath::from(root.join("zess/run/0123456789abcdef.sock"));
    let binary = Path::new(env!("CARGO_BIN_EXE_zess"));
    let build = match zess_build::BUILD_VERSION {
        Some(build) => build.to_owned(),
        None => zess_build::development_version(binary)?,
    };
    let mut proxy = Command::new(binary)
        .arg("remote-proxy")
        .env("XDG_RUNTIME_DIR", root)
        .env("XDG_CONFIG_HOME", root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = proxy.stdin.take().unwrap();
    let mut output = BufReader::new(proxy.stdout.take().unwrap());
    let version = VersionInfo::new(build);
    write_request(
        &mut input,
        &ClientMessage::Hello {
            version: version.clone(),
        },
    )?;
    assert!(
        matches!(read_request(&mut output)?, ServerMessage::Hello { version: peer } if peer == version)
    );

    let mut fixture = Command::new(std::env::current_exe()?)
        .args(["--exact", thread::current().name().unwrap()])
        .env("ZESS_TEST_REPLACEMENT_ROOT", root)
        .env("ZESS_TEST_REPLACEMENT_PROTOCOL", protocol.to_string())
        .stdout(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while !root.join("ready").exists() {
        assert!(
            fixture.try_wait()?.is_none(),
            "fixture exited before binding its socket"
        );
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }

    let original = format!("{name}-session");
    write_request(
        &mut input,
        &ProxyRequest::new(ProxyOperation::AttachSession {
            session_id: original.clone(),
            opening: Some(SessionOpening::Selected {
                endpoint: server.endpoint.as_path().to_str().unwrap().to_owned(),
                config: Some(server.config.to_str().unwrap().to_owned()),
            }),
        }),
    )?;
    let handshake: ProxyHandshake = read_request(&mut output)?;
    assert!(fixture.wait()?.success());
    let ProxyHandshake::Ready {
        session_id: Some(id),
        replaced_protocol,
    } = handshake
    else {
        anyhow::bail!("replacement failed: {handshake:?}");
    };
    assert_eq!(replaced_protocol, Some(protocol));
    assert_ne!(id, original);
    write_request(&mut input, &ClientMessage::Status)?;
    let response: ServerMessage = read_request(&mut output)?;
    drop(input);
    assert!(proxy.wait()?.success());
    assert!(matches!(response, ServerMessage::Status { session_id, .. } if session_id.0 == id));
    let replacement = server.manager.inspect(&server.endpoint)?;
    assert_eq!(replacement.session_id.0, id);
    assert_eq!(replacement.version, version);
    assert_eq!(replacement.name.as_deref(), Some(name));
    assert_eq!(Path::new(&replacement.workspace), server.workspace);
    assert_eq!(Path::new(&replacement.endpoint), server.endpoint.as_path());
    Ok(())
}

#[test]
fn opening_a_clean_legacy_session_restarts_it_automatically() -> Result<()> {
    for protocol in [6, 9] {
        check_automatic_replacement(protocol, "legacy")?;
    }
    Ok(())
}

#[test]
fn opening_a_session_on_a_newer_edit_protocol_uses_its_advertised_replacement_capability()
-> Result<()> {
    check_automatic_replacement(PROTOCOL_VERSION + 1, "newer")
}

fn with_managed_session(
    force: bool,
    protocol: u32,
    run: impl FnOnce(&Server, &server::SessionTarget) -> Result<()>,
) -> Result<()> {
    let server = Server::new();
    let listener = NativeLocalIpc.bind(&server.endpoint)?;
    let (exited, fixture_exit) = mpsc::channel();
    *server.daemons.fixture_exit.lock().unwrap() = Some(fixture_exit);
    let workspace = server.workspace.clone();
    let worker = thread::spawn(move || -> Result<()> {
        serve_managed_session(listener, &workspace, force, protocol)?;
        exited.send(())?;
        Ok(())
    });

    let target = server::SessionTarget::Instance {
        endpoint: server.endpoint.clone(),
        id: zess_protocol::SessionId("newer-session".into()),
    };
    let outcome = run(&server, &target);
    worker.join().unwrap()?;
    outcome
}

#[test]
fn force_stopping_a_session_on_a_newer_edit_protocol_uses_its_advertised_management_request()
-> Result<()> {
    with_managed_session(true, PROTOCOL_VERSION + 1, |server, target| {
        server.manager.stop_target(target, true)?;
        assert_eq!(server.daemons.spawns.load(Ordering::Relaxed), 0);
        Ok(())
    })
}

#[test]
fn force_restarting_a_session_on_a_newer_edit_protocol_uses_its_advertised_management_request()
-> Result<()> {
    with_managed_session(true, PROTOCOL_VERSION + 1, |server, target| {
        let replacement =
            server
                .manager
                .restart_target(target, None, Some(&server.config), true, None)?;
        assert_ne!(replacement.session_id.0, "newer-session");
        assert_eq!(replacement.name.as_deref(), Some("newer"));
        assert_eq!(server.daemons.spawns.load(Ordering::Relaxed), 1);
        Ok(())
    })
}

#[test]
fn opening_a_workspace_replaces_a_clean_session_on_a_different_edit_protocol() -> Result<()> {
    with_managed_session(false, PROTOCOL_VERSION - 1, |server, _| {
        let (stream, replacement) = server.manager.open_workspace(
            &server.workspace,
            &server.endpoint,
            Some(&server.config),
            &[],
        )?;
        assert_ne!(replacement.session_id.0, "newer-session");
        assert_eq!(replacement.name.as_deref(), Some("newer"));
        assert_eq!(replacement.version.protocol_version, PROTOCOL_VERSION);
        assert_eq!(
            server.manager.inspect(&server.endpoint)?.session_id,
            replacement.session_id
        );
        drop(stream);
        Ok(())
    })
}

#[test]
fn stopping_a_clean_endpoint_on_a_different_edit_protocol_does_not_require_force() -> Result<()> {
    with_managed_session(false, PROTOCOL_VERSION - 1, |server, _| {
        server.manager.stop(&server.endpoint, false)?;
        assert_eq!(server.daemons.spawns.load(Ordering::Relaxed), 0);
        Ok(())
    })
}

#[test]
fn restarting_a_clean_session_on_a_different_edit_protocol_does_not_require_force() -> Result<()> {
    with_managed_session(false, PROTOCOL_VERSION - 1, |server, target| {
        let replacement =
            server
                .manager
                .restart_target(target, None, Some(&server.config), false, None)?;
        assert_ne!(replacement.session_id.0, "newer-session");
        assert_eq!(replacement.name.as_deref(), Some("newer"));
        assert_eq!(server.daemons.spawns.load(Ordering::Relaxed), 1);
        Ok(())
    })
}
