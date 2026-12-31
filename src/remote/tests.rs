use std::io::{self, Read, Write};

use anyhow::Result;
use zess_ipc::platform::NativeDaemonControl;
use zess_ipc::{Listener, LocalIpc, NativeLocalIpc, ServerId, SocketPath};
use zess_platform::{NativeFileSystem, NativePlatform};

use super::*;

#[test]
fn proxy_reports_why_it_could_not_open_the_workspace() -> Result<()> {
    use std::error::Error;

    let fixture = tempfile::tempdir()?;
    let workspace = fixture.path().join("missing-workspace");
    let filesystem_error = NativeFileSystem.canonicalize(&workspace).unwrap_err();
    let endpoint = SocketPath::private(fixture.path().join("proxy"));
    let listener = NativeLocalIpc.bind(&endpoint)?;
    let manager = SessionManager::new(
        Arc::new(NativeFileSystem),
        Arc::new(NativeLocalIpc),
        Arc::new(NativeDaemonControl),
        Arc::new(NativePlatform),
    );
    let timeout = Duration::from_secs(2);
    let server = std::thread::spawn(move || -> Result<()> {
        let stream = listener.accept_timeout(timeout)?;
        stream.set_read_timeout(Some(timeout))?;
        serve_proxy_stream(
            stream.try_clone()?,
            stream,
            &manager,
            &NativeFileSystem,
            &NativePlatform,
        )
    });
    let mut stream = NativeLocalIpc.connect(&endpoint)?;
    let mut target = SshTarget::new("unused".into());
    target.request_deadline = Some(Instant::now() + timeout);
    let request = ProxyRequest::new(ProxyOperation::WorkspaceSessions {
        workspace: workspace.to_str().unwrap().into(),
    });
    let error = handshake_proxy(&mut stream, &target, &request, |_| Ok(false))
        .err()
        .context("the proxy must reject the missing workspace")?;
    server.join().unwrap()?;

    assert!(!error.is_retriable());
    assert!(error.to_string().contains("open remote workspace"));
    assert_eq!(
        error.source().map(ToString::to_string).as_deref(),
        Some(filesystem_error.to_string().as_str())
    );
    Ok(())
}

struct RoutedIpc {
    logical: SocketPath,
    physical: SocketPath,
}

impl LocalIpc for RoutedIpc {
    fn discover(&self) -> Result<Vec<SocketPath>> {
        if self.is_present(&self.logical)? {
            Ok(vec![self.logical.clone()])
        } else {
            Ok(Vec::new())
        }
    }

    fn by_id(&self, _: ServerId) -> Result<SocketPath> {
        Ok(self.logical.clone())
    }

    fn prepare(&self, _: &SocketPath) -> Result<()> {
        unreachable!("attaching an existing session must not prepare an endpoint")
    }

    fn connect(&self, endpoint: &SocketPath) -> io::Result<Stream> {
        assert!(endpoint == &self.logical);
        NativeLocalIpc.connect(&self.physical)
    }

    fn bind(&self, _: &SocketPath) -> Result<Listener> {
        unreachable!("attaching an existing session must not bind an endpoint")
    }
}

fn reply_with_remote_session(listener: &Listener) -> Result<()> {
    let mut peer = listener.accept_timeout(Duration::from_secs(5))?;
    peer.set_read_timeout(Some(std::time::Duration::from_secs(2)))?;
    let mut input = BufReader::new(peer.try_clone()?);
    let request: ClientMessage = zess_remote::read_request(&mut input)?;
    assert!(matches!(request, zess_protocol::ClientMessage::Status));
    zess_remote::write_request(
        &mut peer,
        &zess_protocol::ServerMessage::Status {
            version: VersionInfo::new("remote-build"),
            session_id: zess_protocol::SessionId("actual-session".into()),
            name: None,
            server_instance: zess_protocol::ServerInstanceId("instance".into()),
            state_revision: 0,
            pid: 1,
            workspace: "/".into(),
            attached: false,
            modified: false,
            pending: false,
            stop_for_replacement: false,
            prepare_restart: false,
        },
    )?;
    Ok(())
}

#[test]
fn proxy_streams_plugin_calls_and_propagates_rejections() -> Result<()> {
    let fixture = tempfile::tempdir()?;
    let physical = SocketPath::private(fixture.path().join("session.sock"));
    let logical = physical.clone();
    let session = NativeLocalIpc.bind(&physical)?;
    let manager = SessionManager::new(
        Arc::new(NativeFileSystem),
        Arc::new(RoutedIpc { logical, physical }),
        Arc::new(NativeDaemonControl),
        Arc::new(NativePlatform),
    );
    let endpoint = SocketPath::private(fixture.path().join("proxy.sock"));
    let proxy = NativeLocalIpc.bind(&endpoint)?;
    let timeout = Duration::from_secs(5);
    let server = std::thread::spawn(move || -> Result<()> {
        for _ in 0..2 {
            let stream = proxy.accept_timeout(timeout)?;
            stream.set_read_timeout(Some(timeout))?;
            serve_proxy_stream(
                stream.try_clone()?,
                stream,
                &manager,
                &NativeFileSystem,
                &NativePlatform,
            )?;
        }
        Ok(())
    });

    let input = format!("{}界\n", "x".repeat(1024 * 1024 + 32767));
    let expected = input.clone();
    let worker = std::thread::spawn(move || -> Result<()> {
        for response in [
            Err(anyhow!("invalid input")),
            Ok(serde_json::Value::String(expected.clone())),
        ] {
            reply_with_remote_session(&session)?;
            let mut peer = session.accept_timeout(timeout)?;
            peer.set_read_timeout(Some(timeout))?;
            let mut reader = BufReader::new(peer.try_clone()?);
            let ClientMessage::Hello { version } = zess_remote::read_request(&mut reader)? else {
                panic!("expected a management handshake");
            };
            zess_remote::write_request(&mut peer, &ServerMessage::Hello { version })?;
            let ClientMessage::PluginCall {
                expected_instance,
                session_id,
            } = zess_remote::read_request(&mut reader)?
            else {
                panic!("expected a plugin call without a terminal attachment");
            };
            assert_eq!(expected_instance.0, "instance");
            assert_eq!(session_id.0, "actual-session");
            zess_remote::write_request(&mut peer, &ServerMessage::PluginReady)?;
            let mut request = Vec::new();
            zess_protocol::plugin::receive(&mut reader, &mut request)?;
            let mut stdin = request.as_slice();
            let command = zess_protocol::plugin::read_command(&mut stdin)?;
            assert_eq!(command.namespace, "example");
            assert_eq!(command.args, ["write", "--flag"]);
            assert!(command.stdin);
            assert_eq!(stdin, expected.as_bytes());
            zess_protocol::plugin::reply(&mut peer, response, command.json)?;
        }
        Ok(())
    });

    let mut target = SshTarget::new("unused".into());
    target.request_deadline = Some(Instant::now() + timeout);
    let remote = RemoteOptions {
        target,
        bootstrap: Arc::new(zess_remote::InstalledSshBootstrap),
    };
    let request = |json, output: &mut Vec<u8>, errors: &mut Vec<u8>| {
        let stream = NativeLocalIpc.connect(&endpoint)?;
        stream.set_read_timeout(Some(timeout))?;
        let operation = ProxyOperation::PluginCall {
            session_id: SessionId("actual-session".into()),
        };
        let stream = remote.open_operation(stream, operation)?;
        let command = zess_protocol::plugin::Command {
            namespace: "example".into(),
            args: vec!["write".into(), "--flag".into()],
            stdin: true,
            json,
        };
        zess_protocol::plugin::call(stream, &command, input.as_bytes(), output, errors)
    };
    let mut output = Vec::new();
    let mut errors = Vec::new();
    assert_eq!(
        request(true, &mut output, &mut errors)?,
        zess_protocol::plugin::Outcome::Rejected
    );
    assert!(output.is_empty());
    assert!(!errors.is_empty());
    errors.clear();
    assert_eq!(
        request(false, &mut output, &mut errors)?,
        zess_protocol::plugin::Outcome::Completed
    );
    assert!(errors.is_empty());
    assert_eq!(output, input.as_bytes());
    worker.join().unwrap()?;
    server.join().unwrap()?;
    Ok(())
}

#[test]
fn attaching_a_remote_session_uses_the_managers_ipc_route() -> Result<()> {
    let fixture = tempfile::tempdir()?;
    let physical = SocketPath::from(fixture.path().join("physical.sock"));
    let logical = SocketPath::from(fixture.path().join("logical.sock"));
    let listener = NativeLocalIpc.bind(&physical)?;
    let manager = SessionManager::new(
        Arc::new(NativeFileSystem),
        Arc::new(RoutedIpc { logical, physical }),
        Arc::new(NativeDaemonControl),
        Arc::new(NativePlatform),
    );
    let worker = std::thread::spawn(move || -> Result<()> {
        reply_with_remote_session(&listener)?;
        let mut peer = listener.accept()?;
        peer.set_read_timeout(Some(std::time::Duration::from_secs(2)))?;
        let mut bytes = [0; 19];
        peer.read_exact(&mut bytes)?;
        assert_eq!(&bytes, b"remote protocol\0\xff\r\n");
        Ok(())
    });
    let output = prepare_proxy(
        ProxyRequest::new(ProxyOperation::AttachSession {
            session_id: "0123456789abcdef".into(),
            opening: None,
        }),
        &manager,
        &NativeFileSystem,
        &NativePlatform,
        |_| panic!("a compatible session does not require replacement"),
    )?;
    let ProxyOutput::Stream {
        mut stream,
        session_id,
        ..
    } = output
    else {
        panic!("attach must return a protocol stream");
    };
    assert_eq!(session_id, "actual-session");
    stream.write_all(b"remote protocol\0\xff\r\n")?;
    worker.join().unwrap()?;
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn a_session_that_gains_an_attached_terminal_is_not_stopped_for_replacement() -> Result<()> {
    let fixture = tempfile::tempdir()?;
    let endpoint = SocketPath::from(fixture.path().join("legacy.sock"));
    let listener = NativeLocalIpc.bind(&endpoint)?;
    let manager = SessionManager::new(
        Arc::new(NativeFileSystem),
        Arc::new(RoutedIpc {
            logical: endpoint.clone(),
            physical: endpoint,
        }),
        Arc::new(NativeDaemonControl),
        Arc::new(NativePlatform),
    );
    let workspace = fixture.path().to_str().unwrap().to_owned();
    let worker = std::thread::spawn(move || -> Result<()> {
        let accept = || -> Result<Stream> {
            let timeout = Duration::from_secs(3);
            let stream = listener.accept_timeout(timeout)?;
            stream.set_read_timeout(Some(timeout))?;
            Ok(stream)
        };
        let version = VersionInfo {
            protocol_version: 4,
            build_id: "legacy".into(),
        };
        let session_id = SessionId("legacy-session".into());
        let mut status = accept()?;
        let request: ClientMessage = zess_remote::read_request(&mut BufReader::new(&mut status))?;
        assert!(matches!(request, ClientMessage::Status));
        zess_remote::write_request(
            &mut status,
            &ServerMessage::Status {
                version: version.clone(),
                session_id: session_id.clone(),
                name: Some("legacy".into()),
                server_instance: zess_protocol::ServerInstanceId("instance".into()),
                state_revision: 0,
                pid: std::process::id(),
                workspace,
                attached: false,
                modified: false,
                pending: false,
                stop_for_replacement: false,
                prepare_restart: false,
            },
        )?;
        drop(status);

        let mut guard = accept()?;
        let mut management = accept()?;
        for stream in [&mut management, &mut guard] {
            let request: ClientMessage =
                zess_remote::read_request(&mut BufReader::new(&mut *stream))?;
            assert!(matches!(request, ClientMessage::Hello { version: peer }
                if peer.protocol_version == version.protocol_version));
            zess_remote::write_request(
                stream,
                &ServerMessage::Hello {
                    version: version.clone(),
                },
            )?;
        }
        let request: ClientMessage = zess_remote::read_request(&mut BufReader::new(&mut guard))?;
        assert!(
            matches!(request, ClientMessage::Attach { expected_session: Some(expected), .. }
            if expected == session_id)
        );
        zess_remote::write_request(
            &mut guard,
            &ServerMessage::Rejected {
                reason: "another terminal is attached; detach it with Ctrl-z first".into(),
            },
        )?;
        assert!(
            zess_ipc::framing::read(&mut BufReader::new(management), 1024)?.is_none(),
            "replacement sent a management request after the attach was rejected"
        );
        Ok(())
    });
    let outcome = prepare_proxy(
        ProxyRequest::new(ProxyOperation::AttachSession {
            session_id: "legacy".into(),
            opening: Some(SessionOpening::BySelector),
        }),
        &manager,
        &NativeFileSystem,
        &NativePlatform,
        |_| panic!("a session reported clean does not require confirmation"),
    );
    worker.join().unwrap()?;
    let Err(error) = outcome else {
        panic!("opening an incompatible session with an attached terminal must fail");
    };
    assert!(!error.is_retriable());
    assert!(format!("{error:#}").contains("another terminal is attached"));
    Ok(())
}

#[test]
fn force_restarting_a_remote_session_accepts_only_a_y_or_n_keypress() -> Result<()> {
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    use zess_terminal::{ConnectionPage, ConnectionTask};

    let timeout = Duration::from_secs(1);
    for (key, modifiers, expected) in [
        ('y', KeyModifiers::NONE, true),
        ('Y', KeyModifiers::SHIFT, true),
        ('n', KeyModifiers::NONE, false),
        ('N', KeyModifiers::SHIFT, false),
    ] {
        let wake = Arc::new(WakeSignal::default());
        let mut task = ConnectionTask::start(None, wake.clone(), |context| {
            crate::confirm_replacement(
                "remote",
                context,
                &zess_remote::SessionReplacement {
                    session_id: SessionId("legacy-session".into()),
                    name: None,
                    workspace: "/project".into(),
                    protocol_version: 4,
                    attached: true,
                    modified: true,
                },
            )
        })?;
        let mut page = ConnectionPage::new("remote".into());
        assert!(wake.wait(timeout));
        task.update(&mut page);
        let frame = page.frame(80, 24, None);
        assert_eq!(frame.status, "[Y]/[N] · [Esc]/[Ctrl-c] cancel");
        assert!(frame.rows.windows(2).any(|rows| rows[0].spans[0].text
            == "Force restart remote session?"
            && rows[1].spans[0].text == "Session legacy-session"));
        assert!(frame.rows.windows(2).any(|rows| rows[0].spans[0].text
            == "[Y] disconnects terminals and discards unsaved changes."
            && rows[1].spans[0].text == "[N] keeps this session."));

        for event in [
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL)),
            Event::Paste("yes".into()),
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        ] {
            assert!(page.event(&event));
            assert!(
                page.awaiting_input(),
                "{event:?} dismissed the confirmation"
            );
        }

        assert!(page.event(&Event::Key(KeyEvent::new(KeyCode::Char(key), modifiers))));
        assert!(!page.awaiting_input());
        let deadline = Instant::now() + timeout;
        let confirmed = loop {
            if let Some(result) = task.finish() {
                break result??;
            }
            assert!(
                wake.wait(deadline.saturating_duration_since(Instant::now())),
                "the confirmation worker did not reply"
            );
        };
        assert_eq!(confirmed, expected);
    }
    Ok(())
}

#[test]
fn only_confirmation_for_the_displayed_session_authorizes_replacement() -> Result<()> {
    let session: SessionInfo = serde_json::from_value(serde_json::json!({
        "protocol_version": 4,
        "build_id": "legacy",
        "id": "0123456789abcdef",
        "endpoint": "/run/legacy.sock",
        "session_id": "legacy-session",
        "name": "draft",
        "server_instance": "instance",
        "workspace": "/project",
        "pid": 12345,
        "attached": true,
        "modified": true,
    }))?;
    for (reply, expected) in [
        (
            SessionReplacementDecision::Replace {
                session_id: session.session_id.clone(),
            },
            Ok(true),
        ),
        (SessionReplacementDecision::Cancel, Ok(false)),
        (
            SessionReplacementDecision::Replace {
                session_id: SessionId("unrelated-session".into()),
            },
            Err("Restart confirmation identified a different session"),
        ),
    ] {
        let mut input = Vec::new();
        zess_remote::write_request(&mut input, &reply)?;
        let mut output = Vec::new();
        let decision = prompt_for_replacement(&mut input.as_slice(), &mut output, &session);
        assert_eq!(
            decision.as_ref().copied().map_err(ToString::to_string),
            expected.map_err(str::to_owned)
        );
        let prompt = zess_remote::read_request(&mut output.as_slice())?;
        assert!(matches!(
            prompt,
            ProxyHandshake::ConfirmReplacement { session: displayed }
                if displayed.session_id == session.session_id && displayed.attached && displayed.modified
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn declining_replacement_keeps_a_protected_session_running() -> Result<()> {
    let fixture = tempfile::tempdir()?;
    let endpoint = SocketPath::from(fixture.path().join("protected.sock"));
    let listener = NativeLocalIpc.bind(&endpoint)?;
    let manager = SessionManager::new(
        Arc::new(NativeFileSystem),
        Arc::new(RoutedIpc {
            logical: endpoint.clone(),
            physical: endpoint,
        }),
        Arc::new(NativeDaemonControl),
        Arc::new(NativePlatform),
    );
    let workspace = fixture.path().to_str().unwrap().to_owned();
    let worker = std::thread::spawn(move || -> Result<()> {
        let timeout = Duration::from_secs(3);
        let mut stream = listener.accept_timeout(timeout)?;
        stream.set_read_timeout(Some(timeout))?;
        let request: ClientMessage = zess_remote::read_request(&mut BufReader::new(&mut stream))?;
        assert!(matches!(request, ClientMessage::Status));
        zess_remote::write_request(
            &mut stream,
            &ServerMessage::Status {
                version: VersionInfo {
                    protocol_version: 5,
                    build_id: "legacy".into(),
                },
                session_id: SessionId("protected-session".into()),
                name: Some("protected".into()),
                server_instance: zess_protocol::ServerInstanceId("instance".into()),
                state_revision: 0,
                pid: std::process::id(),
                workspace,
                attached: true,
                modified: true,
                pending: false,
                stop_for_replacement: false,
                prepare_restart: false,
            },
        )?;
        drop(stream);
        let stream = listener.accept_timeout(timeout)?;
        stream.set_read_timeout(Some(timeout))?;
        assert!(zess_ipc::framing::read(&mut BufReader::new(stream), 1024)?.is_none());
        Ok(())
    });
    let outcome = prepare_proxy(
        ProxyRequest::new(ProxyOperation::AttachSession {
            session_id: "protected".into(),
            opening: Some(SessionOpening::BySelector),
        }),
        &manager,
        &NativeFileSystem,
        &NativePlatform,
        |session| {
            assert_eq!(session.session_id.0, "protected-session");
            assert_eq!(session.version.protocol_version, 5);
            assert!(session.attached && session.modified);
            Ok(false)
        },
    );
    worker.join().unwrap()?;
    let Err(error) = outcome else {
        panic!("declining restart must leave the session available to its original terminal");
    };
    assert!(!error.is_retriable());
    assert!(format!("{error:#}").contains("Restart of session protected cancelled"));
    Ok(())
}

#[test]
fn bridge_withholds_session_restart_until_the_peer_exits_but_forwards_client_restart() -> Result<()>
{
    use zess_protocol::RestartPlan;

    struct RunningPeer;

    impl ProcessWait for RunningPeer {
        fn wait(&self, _: Duration) -> io::Result<bool> {
            Ok(false)
        }
    }

    let root = tempfile::tempdir()?;
    let endpoint = SocketPath::private(root.path().join("proxy"));
    let listener = NativeLocalIpc.bind(&endpoint)?;
    let forward = |plan| -> Result<_> {
        let mut server = NativeLocalIpc.connect(&endpoint)?;
        let stream = listener.accept_timeout(Duration::from_secs(2))?;
        zess_remote::write_request(&mut server, &ServerMessage::RestartReady { plan })?;
        server.shutdown(Shutdown::Write)?;
        let mut output = Vec::new();
        let result = bridge(
            BufReader::new(io::empty()),
            &mut output,
            stream,
            &RunningPeer,
            |_| unreachable!("the old server is still running"),
        );
        Ok((result, output))
    };

    let (result, output) = forward(RestartPlan::Client)?;
    result?;
    assert!(matches!(
        zess_remote::read_request(&mut output.as_slice())?,
        ServerMessage::RestartReady {
            plan: RestartPlan::Client
        }
    ));

    let (result, output) = forward(RestartPlan::Session {
        session_id: SessionId("restored".into()),
    })?;
    assert!(result.is_err());
    assert!(output.is_empty());
    Ok(())
}
