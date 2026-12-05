use std::{
    io::{self, BufReader, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::Result;
use zess_ipc::platform::{
    DaemonControl, DaemonHandle, DaemonSpec, NativeDaemonControl, ProcessStop, ProcessWait,
};
use zess_ipc::{Listener, LocalIpc, NativeLocalIpc, ServerId, SocketPath, Stream, framing};
use zess_platform::{
    CancellationToken, HostInfo, NativeFileSystem, NativePlatform, Platform, UserDirs,
};
use zess_protocol::{
    ClientMessage, PROTOCOL_VERSION, ProtocolMismatch, ServerMessage, VersionInfo,
};

#[path = "../src/server.rs"]
pub mod server;

struct ScopedIpc {
    endpoint: SocketPath,
    stale: SocketPath,
    log: PathBuf,
}

impl LocalIpc for ScopedIpc {
    fn prepare(&self, endpoint: &SocketPath) -> Result<()> {
        NativeLocalIpc.prepare(endpoint)
    }

    fn connect(&self, endpoint: &SocketPath) -> io::Result<Stream> {
        NativeLocalIpc.connect(endpoint)
    }

    fn bind(&self, endpoint: &SocketPath) -> Result<Listener> {
        NativeLocalIpc.bind(endpoint)
    }

    fn discover(&self) -> Result<Vec<SocketPath>> {
        Ok(vec![self.endpoint.clone(), self.stale.clone()])
    }

    fn by_id(&self, id: ServerId) -> Result<SocketPath> {
        Ok(SocketPath::from(
            self.endpoint.as_path().with_file_name(format!("{id}.sock")),
        ))
    }

    fn for_workspace(&self, _: &Path) -> Result<SocketPath> {
        Ok(self.endpoint.clone())
    }

    fn log_path(&self, _: &SocketPath) -> PathBuf {
        self.log.clone()
    }
}

struct TestHost(PathBuf);

impl Platform for TestHost {
    fn host_info(&self) -> HostInfo {
        NativePlatform.host_info()
    }

    fn user_dirs(&self) -> Result<UserDirs> {
        NativePlatform.user_dirs()
    }

    fn current_dir(&self) -> io::Result<PathBuf> {
        Ok(self.0.clone())
    }

    fn current_exe(&self) -> io::Result<PathBuf> {
        Ok(PathBuf::from(env!("CARGO_BIN_EXE_zess")))
    }

    fn absolute_path(&self, path: &Path) -> io::Result<PathBuf> {
        NativePlatform.absolute_path(path)
    }

    fn process_id(&self) -> u32 {
        NativePlatform.process_id()
    }

    fn system_time(&self) -> std::time::SystemTime {
        NativePlatform.system_time()
    }
}

struct TestDaemons {
    log: PathBuf,
    spawns: AtomicUsize,
    stops: Arc<AtomicUsize>,
    reject_watch: AtomicBool,
    cancel_after_spawn: std::sync::Mutex<Option<(CancellationToken, std::sync::mpsc::Sender<u32>)>>,
    fixture_exit: std::sync::Mutex<Option<mpsc::Receiver<()>>>,
}

impl TestDaemons {
    fn check_watch(&self) -> Result<()> {
        if self.reject_watch.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "process watch unavailable",
            )
            .into());
        }
        Ok(())
    }
}

struct TestStopPeer {
    target: Box<dyn ProcessStop>,
    stops: Arc<AtomicUsize>,
    fixture_exit: Option<mpsc::Receiver<()>>,
}

impl ProcessWait for TestStopPeer {
    fn wait(&self, timeout: Duration) -> io::Result<bool> {
        if let Some(exit) = &self.fixture_exit {
            return match exit.recv_timeout(timeout) {
                Ok(()) => Ok(true),
                Err(mpsc::RecvTimeoutError::Timeout) => Ok(false),
                Err(mpsc::RecvTimeoutError::Disconnected) => Err(io::ErrorKind::BrokenPipe.into()),
            };
        }
        self.target.wait(timeout)
    }
}

impl ProcessStop for TestStopPeer {
    fn is_peer(&self, stream: &Stream) -> Result<bool> {
        self.target.is_peer(stream)
    }

    fn terminate(&self) -> Result<()> {
        assert!(
            self.fixture_exit.is_none(),
            "the test process serves the fixture endpoint"
        );
        self.stops.fetch_add(1, Ordering::Relaxed);
        self.target.terminate()
    }
}

impl DaemonControl for TestDaemons {
    fn watch(&self, stream: &Stream) -> Result<Box<dyn ProcessWait>> {
        self.check_watch()?;
        NativeDaemonControl.watch(stream)
    }

    fn connect_for_stop(
        &self,
        ipc: &dyn LocalIpc,
        endpoint: &SocketPath,
    ) -> Result<(Stream, Box<dyn ProcessStop>)> {
        self.check_watch()?;
        let (stream, target) = NativeDaemonControl.connect_for_stop(ipc, endpoint)?;
        Ok((
            stream,
            Box::new(TestStopPeer {
                target,
                stops: self.stops.clone(),
                fixture_exit: self.fixture_exit.lock().unwrap().take(),
            }),
        ))
    }

    fn spawn(&self, specification: &DaemonSpec) -> Result<DaemonHandle> {
        self.spawns.fetch_add(1, Ordering::Relaxed);
        let daemon = NativeDaemonControl.spawn(specification)?;
        let cancellation = self.cancel_after_spawn.lock().unwrap().take();
        if let Some((token, pid)) = cancellation {
            token.cancel();
            pid.send(daemon.id()).unwrap();
        }
        Ok(daemon)
    }
}

struct Server {
    root: tempfile::TempDir,
    manager: server::SessionManager,
    daemons: Arc<TestDaemons>,
    endpoint: SocketPath,
    workspace: PathBuf,
    config: PathBuf,
}

impl Server {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let workspace = workspace.canonicalize().unwrap();
        let config = root.path().join("init.w");
        std::fs::write(&config, "").unwrap();
        let endpoint = SocketPath::from(root.path().join("0123456789abcdef.sock"));
        let daemons = Arc::new(TestDaemons {
            log: root.path().join("server.log"),
            spawns: AtomicUsize::new(0),
            stops: Arc::default(),
            reject_watch: AtomicBool::new(false),
            cancel_after_spawn: Mutex::default(),
            fixture_exit: Mutex::default(),
        });
        let ipc = Arc::new(ScopedIpc {
            endpoint: endpoint.clone(),
            stale: SocketPath::from(root.path().join("unreachable.sock")),
            log: daemons.log.clone(),
        });
        let manager = server::SessionManager::new(
            Arc::new(NativeFileSystem),
            ipc,
            daemons.clone(),
            Arc::new(TestHost(root.path().to_owned())),
        );
        Self {
            root,
            manager,
            daemons,
            endpoint,
            workspace,
            config,
        }
    }

    fn start(&self) -> server::SessionInfo {
        self.manager
            .create(&self.workspace, Some(&self.config), &[], None)
            .unwrap_or_else(|error| {
                panic!(
                    "{error:#}\n{}",
                    std::fs::read_to_string(&self.daemons.log).unwrap_or_default()
                )
            })
    }
}

fn wait_for_endpoint_removal(endpoint: &SocketPath) -> bool {
    let deadline = Instant::now() + Duration::from_secs(3);
    while endpoint.is_present().unwrap() {
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
    true
}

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
fn restarting_does_not_spawn_a_replacement_when_process_cannot_be_watched() {
    let server = Server::new();
    server.start();
    server.daemons.reject_watch.store(true, Ordering::Relaxed);
    let error = server
        .manager
        .restart(&server.endpoint, None, Some(&server.config), false)
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(server.daemons.spawns.load(Ordering::Relaxed), 1);
    server.daemons.reject_watch.store(false, Ordering::Relaxed);
}

impl Drop for Server {
    fn drop(&mut self) {
        if self.manager.inspect(&self.endpoint).is_ok() {
            let _ = self.manager.stop(&self.endpoint, true);
            let deadline = Instant::now() + Duration::from_secs(3);
            while self.endpoint.is_present().unwrap_or(false) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
        }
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

#[test]
fn restarting_replaces_the_daemon_and_preserves_the_workspace_endpoint() {
    let server = Server::new();
    let before = server.start();
    let after = server
        .manager
        .restart(&server.endpoint, None, Some(&server.config), false)
        .unwrap();
    assert_ne!(after.pid, before.pid);
    assert_ne!(after.server_instance, before.server_instance);
    assert_eq!(after.workspace, before.workspace);
    assert_eq!(after.endpoint, before.endpoint);
    assert_eq!(server.daemons.spawns.load(Ordering::Relaxed), 2);
}

#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
fn check_legacy_replacement(protocol: u32) -> Result<()> {
    let server = Server::new();
    let listener = NativeLocalIpc.bind(&server.endpoint)?;
    let (exited, fixture_exit) = mpsc::channel();
    *server.daemons.fixture_exit.lock().unwrap() = Some(fixture_exit);
    let workspace = server.workspace.clone();
    let worker = thread::spawn(move || -> Result<()> {
        serve_legacy_replacement(listener, protocol, &workspace)?;
        exited.send(())?;
        Ok(())
    });
    let opened = server.manager.connect_or_replace_selected(
        &server::SessionTarget::Instance {
            endpoint: server.endpoint.clone(),
            id: zess_protocol::SessionId("legacy-session".into()),
        },
        Some(&server.config),
        |_| panic!("a clean detached session does not require confirmation"),
    );
    let opened = opened?;
    let mut stream = opened.stream;
    let replacement = opened.info;
    worker.join().unwrap()?;
    assert_eq!(opened.replaced_protocol, Some(protocol));
    assert_eq!(replacement.version.protocol_version, PROTOCOL_VERSION);
    assert_ne!(replacement.session_id.0, "legacy-session");
    assert_eq!(replacement.name.as_deref(), Some("legacy"));
    assert_eq!(Path::new(&replacement.workspace), server.workspace);
    assert_eq!(Path::new(&replacement.endpoint), server.endpoint.as_path());
    assert!(opened.process.is_peer(&stream)?);
    framing::write(&mut stream, &ClientMessage::Status)?;
    assert!(matches!(
        receive_server_message(&mut BufReader::new(stream)),
        ServerMessage::Status { session_id, .. } if session_id == replacement.session_id
    ));
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn opening_a_clean_legacy_session_restarts_it_automatically() -> Result<()> {
    for protocol in [6, 9] {
        check_legacy_replacement(protocol)?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn with_session_on_newer_edit_protocol(
    expected_force: Option<bool>,
    run: impl FnOnce(&Server, &server::SessionTarget) -> Result<()>,
) -> Result<()> {
    use serde_json::{Value, json};

    let protocol = PROTOCOL_VERSION + 1;
    let server = Server::new();
    let listener = NativeLocalIpc.bind(&server.endpoint)?;
    let (exited, fixture_exit) = mpsc::channel();
    *server.daemons.fixture_exit.lock().unwrap() = Some(fixture_exit);
    let workspace = server.workspace.clone();
    let worker = thread::spawn(move || -> Result<()> {
        let accept = || -> Result<BufReader<Stream>> {
            let timeout = Duration::from_secs(3);
            let stream = listener.accept_timeout(timeout)?;
            stream.set_read_timeout(Some(timeout))?;
            Ok(BufReader::new(stream))
        };
        let mut status = accept()?;
        let frame = framing::read(&mut status, 1024)?.expect("the manager must probe status");
        assert_eq!(framing::decode::<Value>(&frame)?, json!({"type": "status"}));
        framing::write(
            status.get_mut(),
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
                "attached": expected_force == Some(true),
                "modified": expected_force == Some(true),
                "pending": false,
                "stop_for_replacement": expected_force.is_some(),
            }),
        )?;
        drop(status);

        let mut management = accept()?;
        let request = framing::read(&mut management, 1024)?;
        if let Some(force) = expected_force {
            let frame = request.expect("the advertised management request must be used");
            assert_eq!(
                framing::decode::<Value>(&frame)?,
                json!({
                    "type": "stop_for_replacement",
                    "expected_session": "newer-session",
                    "expected_instance": "newer-instance",
                    "force": force,
                }),
            );
            framing::write(management.get_mut(), &json!({"type": "exited"}))?;
            drop(listener);
            exited.send(())?;
        } else {
            assert!(request.is_none());
        }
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

#[cfg(target_os = "linux")]
#[test]
fn opening_a_session_on_a_newer_edit_protocol_uses_its_advertised_replacement_capability()
-> Result<()> {
    with_session_on_newer_edit_protocol(Some(false), |server, target| {
        let opened =
            server
                .manager
                .connect_or_replace_selected(target, Some(&server.config), |_| {
                    panic!("a clean session should not require confirmation")
                })?;
        let replacement = opened.info;
        assert_eq!(opened.replaced_protocol, Some(PROTOCOL_VERSION + 1));
        assert_eq!(replacement.version.protocol_version, PROTOCOL_VERSION);
        assert_ne!(replacement.session_id.0, "newer-session");
        assert_eq!(replacement.name.as_deref(), Some("newer"));
        assert_eq!(server.daemons.spawns.load(Ordering::Relaxed), 1);
        Ok(())
    })
}

#[cfg(target_os = "linux")]
#[test]
fn opening_a_session_with_an_unknown_management_contract_preserves_the_session() -> Result<()> {
    with_session_on_newer_edit_protocol(None, |server, target| {
        let opened =
            server
                .manager
                .connect_or_replace_selected(target, Some(&server.config), |_| {
                    panic!("an unknown management contract does not permit replacement")
                });
        let error = opened
            .err()
            .expect("unknown management contract must be rejected");
        let cause = error.into_cause();
        let mismatch = cause.downcast_ref::<ProtocolMismatch>().unwrap();
        assert_eq!(mismatch.actual.protocol_version, PROTOCOL_VERSION + 1);
        assert_eq!(server.daemons.spawns.load(Ordering::Relaxed), 0);
        Ok(())
    })
}

#[cfg(target_os = "linux")]
#[test]
fn force_stopping_a_session_on_a_newer_edit_protocol_uses_its_advertised_management_request()
-> Result<()> {
    with_session_on_newer_edit_protocol(Some(true), |server, target| {
        server.manager.stop_target(target, true)?;
        assert_eq!(server.daemons.spawns.load(Ordering::Relaxed), 0);
        Ok(())
    })
}

#[cfg(target_os = "linux")]
#[test]
fn force_restarting_a_session_on_a_newer_edit_protocol_uses_its_advertised_management_request()
-> Result<()> {
    with_session_on_newer_edit_protocol(Some(true), |server, target| {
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
    let (_stream, selected, _) = manager.connect_selected(&selected.unwrap()).unwrap();
    assert_eq!(selected.session_id, started.session_id);
}

#[test]
fn operations_by_session_id_reject_a_replacement_at_the_same_endpoint() {
    let server = Server::new();
    let original = server.start();
    let target = server.manager.resolve(&original.session_id.0).unwrap();

    let replacement = server
        .manager
        .restart(&server.endpoint, None, Some(&server.config), false)
        .unwrap();
    assert_ne!(replacement.session_id, original.session_id);

    let unavailable = format!("session {} is no longer available", original.session_id.0);
    let error = server.manager.inspect_target(&target).unwrap_err();
    assert_eq!(error.to_string(), unavailable);
    let error = server.manager.connect_selected(&target).err().unwrap();
    assert_eq!(error.to_string(), unavailable);
    let error = server.manager.stop_target(&target, true).unwrap_err();
    assert_eq!(error.to_string(), unavailable);
    let error = server
        .manager
        .restart_target(
            &target,
            Some(&server.workspace),
            Some(&server.config),
            true,
            Some(&original.session_id.0),
        )
        .unwrap_err();
    assert_eq!(error.to_string(), unavailable);

    let target = server
        .manager
        .session_at(server.endpoint.as_path(), replacement.session_id.clone())
        .unwrap();
    let current = server.manager.inspect_target(&target).unwrap();
    assert_eq!(current.session_id, replacement.session_id);
}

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
fn a_protocol_mismatch_does_not_start_another_session() {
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
            })
            .unwrap(),
        )
        .unwrap();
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

#[test]
fn cancelling_a_force_stop_wait_does_not_signal_the_daemon() {
    let server = Server::new();
    // Resolve the build ID before timing the handshake.
    // Development builds may hash the entire executable here.
    server
        .manager
        .check_protocol(&VersionInfo::new("fixture-peer"))
        .unwrap();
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
        .set_read_timeout(Some(Duration::from_secs(2)))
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
