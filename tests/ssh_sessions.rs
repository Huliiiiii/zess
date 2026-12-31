#![cfg(target_os = "linux")]

use std::{
    io::{self, BufReader, Read},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use zess_platform::SystemProcessRunner;
use zess_protocol::{ClientMessage, PROTOCOL_VERSION, ServerMessage, SessionId, VersionInfo};
use zess_remote::{
    Connector, ProxyOperation, ProxyRequest, SshConnection, SshConnector, SshTarget,
};

#[test]
fn ssh_addresses_select_the_remote_workspace_and_connection() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    struct MockSshProcesses(Vec<PathBuf>);

    impl Drop for MockSshProcesses {
        fn drop(&mut self) {
            for path in &self.0 {
                if let Ok(pid) = std::fs::read_to_string(path)
                    && let Ok(pid) = pid.trim().parse::<u32>()
                    && pid > 1
                {
                    let _ = Command::new("/bin/sh")
                        .args(["-c", "kill -TERM \"$1\"", "sh", &pid.to_string()])
                        .stderr(Stdio::null())
                        .status();
                }
            }
        }
    }

    let directory = tempfile::tempdir()?;
    let runtime = directory.path().join("runtime");
    std::fs::create_dir(&runtime)?;
    let mut processes = MockSshProcesses(Vec::new());
    let executable = directory.path().join("ssh");
    std::fs::write(
        &executable,
        r#"#!/bin/sh
for arg do command=$arg; done
if [ "$1" = "-G" ]; then
    printf 'hostname %s\nport 22\n' "$command"
    exit 0
fi
case "$command" in
    *"remote-proxy --multiplex"*) ;;
    *uname*) printf '%s\n' Linux x86_64; exit 0 ;;
    *sha256sum*) exit 0 ;;
    *"command -v zess"*) printf '%s\n' path; exit 0 ;;
    *) printf '%s\n' 'unexpected SSH command' >&2; exit 1 ;;
esac
printf '%s\n' "$@" > "$ZESS_CAPTURE.args"
printf '%s\n' "$$" >> "$ZESS_CAPTURE.pid"
unset ZESS_SSH_ASKPASS_ENDPOINT
exec "$ZESS_BINARY" remote-proxy --multiplex
"#,
    )?;
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))?;
    for (index, (authority, host, user, port, name)) in [
        ("pca:", "pca", None, None, "path"),
        ("pca", "pca", None, None, "目录 with space"),
        ("alice@pca:2222", "pca", Some("alice"), Some("2222"), "work"),
        ("[::1]:2200", "::1", None, Some("2200"), "work"),
    ]
    .into_iter()
    .enumerate()
    {
        let workspace = directory.path().join(name);
        let uri = format!("ssh://{authority}{}", workspace.display());
        // The first two URIs describe the same SSH target and share its process.
        let capture = directory
            .path()
            .join(format!("capture-{}", index.saturating_sub(1)));
        let pid = capture.with_extension("pid");
        if !processes.0.contains(&pid) {
            processes.0.push(pid.clone());
        }
        let output = Command::new(env!("CARGO_BIN_EXE_zess"))
            .args(["session", "new", &uri])
            .env("PATH", directory.path())
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("XDG_CACHE_HOME", directory.path().join("cache"))
            .env("ZESS_CAPTURE", &capture)
            .env("ZESS_BINARY", env!("CARGO_BIN_EXE_zess"))
            .output()?;
        assert!(!output.status.success());
        assert_eq!(std::fs::read_to_string(pid)?.lines().count(), 1);
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains(&format!("open remote workspace {}", workspace.display())),
            "{uri}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let args = std::fs::read_to_string(capture.with_extension("args"))?;
        let args: Vec<_> = args.lines().collect();
        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "--" && pair[1] == host)
        );
        if let Some(user) = user {
            assert!(
                args.windows(2)
                    .any(|pair| pair[0] == "-l" && pair[1] == user)
            );
        }
        if let Some(port) = port {
            assert!(
                args.windows(2)
                    .any(|pair| pair[0] == "-p" && pair[1] == port)
            );
        }
    }
    Ok(())
}

#[test]
fn conflicting_ssh_addresses_are_rejected_before_connecting() -> Result<()> {
    for args in [
        vec!["ssh://pca:/path", "--ssh", "other"],
        vec!["ssh://pca:/path", "--remote-workspace", "/other"],
        vec!["ssh://alice@pca:22/path", "--ssh-user", "bob"],
        vec!["ssh://pca:22/path", "--ssh-port", "23"],
        vec!["ssh://pca:/path", "ssh://other:/path"],
        vec!["ssh://user:password@pca/path"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_zess"))
            .args(&args)
            .output()?;
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("conflict")
                || stderr.contains("only one")
                || stderr.contains("password"),
            "{stderr}"
        );
    }
    Ok(())
}

#[test]
fn stop_and_restart_reject_ambiguous_targets_before_connecting() -> Result<()> {
    let directory = tempfile::tempdir()?;
    for (command, args, expected) in [
        ("restart", vec!["first", "second"], "select a session once"),
        (
            "stop",
            vec!["first", "--session", "second"],
            "select a session once",
        ),
        (
            "restart",
            vec!["--session", "first", "--session", "second"],
            "select a session once",
        ),
        (
            "stop",
            vec!["first", "--remote-workspace", "/other"],
            "usage: zess session stop",
        ),
        (
            "stop",
            vec!["--workspace", "/one", "--remote-workspace", "/two"],
            "conflicts",
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_zess"))
            .args(["session", command, "--ssh", "test.invalid", "--force"])
            .args(args)
            .env("PATH", directory.path())
            .output()?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(stderr.contains(expected), "{stderr}");
    }
    Ok(())
}

#[test]
fn an_ssh_address_after_double_dash_remains_a_positional_argument() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let output = Command::new(env!("CARGO_BIN_EXE_zess"))
        .args(["session", "attach", "--", "ssh://pca:/path"])
        .env("XDG_RUNTIME_DIR", directory.path())
        .output()?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unknown session: ssh://pca:/path"));
    Ok(())
}

struct UnconfirmedProxy {
    process: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    handshake: zess_remote::ProxyHandshake,
}

fn proxy_hello(
    input: &mut ChildStdin,
    output: &mut BufReader<ChildStdout>,
    version: &VersionInfo,
) -> Result<()> {
    zess_remote::write_request(
        input,
        &ClientMessage::Hello {
            version: version.clone(),
        },
    )?;
    let reply: ServerMessage = zess_remote::read_request(output)?;
    ensure!(matches!(reply, ServerMessage::Hello { version: peer } if &peer == version));
    Ok(())
}

impl UnconfirmedProxy {
    fn connect(
        mut command: Command,
        version: &VersionInfo,
    ) -> Result<(Child, ChildStdin, BufReader<ChildStdout>)> {
        let mut process = command
            .arg("remote-proxy")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut input = process.stdin.take().unwrap();
        let mut output = BufReader::new(process.stdout.take().unwrap());
        proxy_hello(&mut input, &mut output, version)?;
        Ok((process, input, output))
    }

    fn open(command: Command, operation: ProxyOperation, version: &VersionInfo) -> Result<Self> {
        let (process, mut input, mut output) = Self::connect(command, version)?;
        zess_remote::write_request(&mut input, &ProxyRequest::new(operation))?;
        let handshake = zess_remote::read_request(&mut output)?;
        Ok(Self {
            process,
            input,
            output,
            handshake,
        })
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "The fixture drives abandoned and confirmed first attachments against one runtime so it can compare published sessions and leftover process endpoints."
)]
fn check_first_attachment_cleanup(name: Option<&str>) -> Result<()> {
    let root = tempfile::tempdir()?;
    let runtime = root.path().join("runtime");
    let workspace = root.path().join("workspace");
    let config = root.path().join("config");
    for path in [&runtime, &workspace, &config] {
        std::fs::create_dir(path)?;
    }
    let binary = Path::new(env!("CARGO_BIN_EXE_zess"));
    let build_id = match zess_build::BUILD_VERSION {
        Some(version) => version.to_owned(),
        None => zess_build::development_version(binary)?,
    };
    let version = VersionInfo::new(build_id);
    let command = || {
        let mut command = Command::new(binary);
        command
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("XDG_CONFIG_HOME", &config);
        command
    };
    let listed = || -> Result<Vec<Value>> {
        let output = command().args(["session", "list", "--json"]).output()?;
        ensure!(
            output.status.success(),
            "session list: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    };

    let workspace = workspace.to_str().unwrap().to_owned();
    let operation = if let Some(name) = name {
        ProxyOperation::CreateAndAttach {
            name: name.to_owned(),
            workspace,
            config: None,
        }
    } else {
        ProxyOperation::Attach {
            workspace,
            files: Vec::new(),
            config: None,
        }
    };
    let open = || UnconfirmedProxy::open(command(), operation.clone(), &version);
    let open_for_attach = || -> Result<_> {
        let UnconfirmedProxy {
            process,
            input,
            output,
            handshake,
        } = open()?;
        let zess_remote::ProxyHandshake::Ready {
            session_id: Some(id),
            ..
        } = handshake
        else {
            anyhow::bail!("proxy did not create the session");
        };
        Ok((process, input, output, id))
    };

    let (mut proxy, input, _output, abandoned_id) = open_for_attach()?;
    assert_eq!(listed()?, Vec::<Value>::new());
    if name.is_some() {
        let UnconfirmedProxy {
            mut process,
            input,
            output: _output,
            handshake,
        } = open()?;
        drop(input);
        assert!(process.wait()?.success());
        assert!(matches!(
            handshake,
            zess_remote::ProxyHandshake::Failed {
                retry: zess_remote::ProxyFailureRetry::RequiresIntervention,
                ..
            }
        ));
    }
    // SSH closes the proxy input when the client disconnects before editor Hello/Attach.
    drop(input);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = proxy.try_wait()? {
            assert!(status.success());
            break;
        }
        if Instant::now() >= deadline {
            proxy.kill()?;
            proxy.wait()?;
            anyhow::bail!("proxy did not exit after disconnection");
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(listed()?, Vec::<Value>::new());
    assert!(std::fs::read_dir(runtime.join("zess/run"))?.all(|entry| {
        entry.is_ok_and(|entry| entry.path().extension().is_none_or(|ext| ext != "sock"))
    }));

    let (mut proxy, mut input, mut output, id) = open_for_attach()?;
    let attached = (|| -> Result<()> {
        ensure!(id != abandoned_id);
        proxy_hello(&mut input, &mut output, &version)?;
        zess_remote::write_request(
            &mut input,
            &ClientMessage::Attach {
                expected_session: Some(SessionId(id.clone())),
                client_id: "retry".into(),
                width: 80,
                height: 24,
                files: Vec::new(),
                initial_documents: false,
            },
        )?;
        for message in ["pending", "attached", "snapshot"] {
            let reply: ServerMessage = zess_remote::read_request(&mut output)?;
            ensure!(matches!(
                (message, reply),
                ("pending", ServerMessage::AttachPending)
                    | ("attached", ServerMessage::Attached { .. })
                    | ("snapshot", ServerMessage::Snapshot { .. })
            ));
        }
        zess_remote::write_request(&mut input, &ClientMessage::ConfirmAttach)?;
        let reply: ServerMessage = zess_remote::read_request(&mut output)?;
        ensure!(matches!(reply, ServerMessage::AttachConfirmed));
        let entries = listed()?;
        ensure!(entries.len() == 1 && entries[0]["session_id"] == id);
        ensure!(entries[0]["name"] == json!(name));
        Ok(())
    })();
    drop(input);
    drop(output);
    if attached.is_ok() || !listed()?.is_empty() {
        let stopped = command().args(["session", "stop", &id]).output()?;
        ensure!(
            stopped.status.success(),
            "fixture stop: {}",
            String::from_utf8_lossy(&stopped.stderr)
        );
    }
    proxy.wait()?;
    attached
}

#[test]
fn a_disconnected_proxy_leaves_the_workspace_available_for_a_fresh_attach() -> Result<()> {
    check_first_attachment_cleanup(None)
}

#[test]
fn a_disconnected_proxy_releases_the_name_of_an_unconfirmed_session() -> Result<()> {
    check_first_attachment_cleanup(Some("team/review"))
}

#[test]
fn the_remote_proxy_attaches_only_to_the_restored_session_id() -> Result<()> {
    use zess_remote::ProxyHandshake;

    let root = tempfile::tempdir()?;
    let binary = Path::new(env!("CARGO_BIN_EXE_zess"));
    let version = VersionInfo::new(match zess_build::BUILD_VERSION {
        Some(version) => version.to_owned(),
        None => zess_build::development_version(binary)?,
    });
    let install = tempfile::tempdir_in(binary.parent().unwrap())?;
    let previous = install.path().join("previous");
    std::fs::hard_link(binary, &previous)?;
    let command = |program: &Path| {
        let mut command = Command::new(program);
        command
            .current_dir(root.path())
            .env("XDG_RUNTIME_DIR", root.path())
            .env("XDG_CONFIG_HOME", root.path());
        command
    };
    let created = command(&previous)
        .args(["session", "new", "other", "--json"])
        .output()?;
    ensure!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let original: Value = serde_json::from_slice(&created.stdout)?;
    let original_id = original["session_id"]
        .as_str()
        .context("created session ID")?;
    std::fs::remove_file(previous)?;
    let mut proxy = UnconfirmedProxy::open(
        command(binary),
        ProxyOperation::Restart {
            session_id: Some(original_id.into()),
            workspace: None,
            config: None,
            force: false,
        },
        &version,
    )?;
    ensure!(
        matches!(proxy.handshake, ProxyHandshake::Ready { .. }),
        "{:?}",
        proxy.handshake
    );
    let response: Value = zess_remote::read_request(&mut proxy.output)?;
    drop(proxy.input);
    ensure!(proxy.process.wait()?.success());
    let restored_id = response["session"]["session_id"]
        .as_str()
        .context("restored session ID")?;
    assert_ne!(restored_id, original_id);
    let attach = |id: &str| -> Result<_> {
        let mut proxy = UnconfirmedProxy::open(
            command(binary),
            ProxyOperation::AttachSession {
                session_id: id.into(),
                opening: None,
            },
            &version,
        )?;
        drop(proxy.input);
        ensure!(proxy.process.wait()?.success());
        Ok(proxy.handshake)
    };
    let stale = attach(original_id);
    let restored = attach(restored_id);
    let stopped = command(binary)
        .args(["session", "stop", restored_id])
        .output()?;
    ensure!(
        stopped.status.success(),
        "{}",
        String::from_utf8_lossy(&stopped.stderr)
    );
    assert!(matches!(stale?, ProxyHandshake::Failed { .. }));
    assert!(
        matches!(restored?, ProxyHandshake::Ready { session_id: Some(id), .. } if restored_id == id)
    );
    Ok(())
}

#[test]
fn recreating_a_remote_workspace_neither_attaches_to_nor_replaces_a_named_session() -> Result<()> {
    use zess_remote::{ProxyFailureRetry, ProxyHandshake};

    let root = tempfile::tempdir()?;
    let binary = Path::new(env!("CARGO_BIN_EXE_zess"));
    let version = VersionInfo::new(match zess_build::BUILD_VERSION {
        Some(version) => version.to_owned(),
        None => zess_build::development_version(binary)?,
    });
    let command = || {
        let mut command = Command::new(binary);
        command
            .current_dir(root.path())
            .env("XDG_RUNTIME_DIR", root.path())
            .env("XDG_CONFIG_HOME", root.path());
        command
    };
    let created = command()
        .args(["session", "new", "other", "--json"])
        .output()?;
    ensure!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let recreate = |name| -> Result<_> {
        let mut proxy = UnconfirmedProxy::open(
            command(),
            ProxyOperation::RecreateAndAttach {
                name,
                workspace: root.path().to_str().unwrap().to_owned(),
                config: None,
            },
            &version,
        )?;
        drop(proxy.input);
        ensure!(proxy.process.wait()?.success());
        Ok(proxy.handshake)
    };

    let unnamed = recreate(None);
    let occupied = recreate(Some("other".into()));
    let original: Value = serde_json::from_slice(&created.stdout)?;
    let original_id = original["session_id"]
        .as_str()
        .context("created session ID")?;
    let stopped = command().args(["session", "stop", original_id]).output()?;
    ensure!(
        stopped.status.success(),
        "{}",
        String::from_utf8_lossy(&stopped.stderr)
    );
    assert!(matches!(
        unnamed?,
        ProxyHandshake::Ready { session_id: Some(id), .. } if original_id != id
    ));
    assert!(matches!(
        occupied?,
        ProxyHandshake::Failed {
            retry: ProxyFailureRetry::RequiresIntervention,
            ..
        }
    ));
    Ok(())
}

#[test]
fn a_running_proxy_recreates_the_session_after_an_atomic_upgrade() -> Result<()> {
    let binary = Path::new(env!("CARGO_BIN_EXE_zess"));
    let install = tempfile::tempdir_in(binary.parent().unwrap())?;
    let program = install.path().join("zess");
    std::fs::hard_link(binary, &program)?;
    let root = tempfile::tempdir()?;
    let version = VersionInfo::new(match zess_build::BUILD_VERSION {
        Some(version) => version.to_owned(),
        None => zess_build::development_version(binary)?,
    });
    let mut command = Command::new(&program);
    command
        .current_dir(root.path())
        .env("XDG_RUNTIME_DIR", root.path())
        .env("XDG_CONFIG_HOME", root.path());
    let (mut process, mut input, mut output) = UnconfirmedProxy::connect(command, &version)?;

    // The Hello reply establishes that the proxy is running the old directory entry.
    let replacement = install.path().join("replacement");
    std::os::unix::fs::symlink(binary, &replacement)?;
    std::fs::rename(replacement, program)?;
    zess_remote::write_request(
        &mut input,
        &ProxyRequest::new(ProxyOperation::RecreateAndAttach {
            name: Some("review".to_owned()),
            workspace: root.path().to_str().unwrap().to_owned(),
            config: None,
        }),
    )?;
    let reply: zess_remote::ProxyHandshake = zess_remote::read_request(&mut output)?;
    drop(input);
    ensure!(process.wait()?.success());
    assert!(
        matches!(
            reply,
            zess_remote::ProxyHandshake::Ready {
                session_id: Some(_),
                ..
            }
        ),
        "{reply:?}"
    );
    Ok(())
}

struct RemoteSession {
    directory: tempfile::TempDir,
    binary: PathBuf,
    host: String,
    ssh_config: PathBuf,
    sessions: Vec<String>,
    tmux_socket: String,
    pane_started: bool,
}

impl RemoteSession {
    fn new() -> Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix("zess-ssh-sessions-")
            .tempdir()?;
        let tmux_socket = directory
            .path()
            .join("tmux.sock")
            .to_string_lossy()
            .into_owned();
        Ok(Self {
            directory,
            binary: std::env::var_os("ZESS_TEST_SSH_BINARY").map_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_zess")), PathBuf::from),
            host: std::env::var("ZESS_TEST_SSH_HOST").unwrap_or_else(|_| "zess-fixture".to_owned()),
            ssh_config: std::env::var_os("ZESS_TEST_SSH_CONFIG").map(PathBuf::from)
                .context("set ZESS_TEST_SSH_CONFIG to an isolated localhost fixture with its own keys, known_hosts and remote runtime directories")?,
            sessions: Vec::new(),
            tmux_socket,
            pane_started: false,
        })
    }

    fn new_release() -> Result<Self> {
        ensure!(
            zess_build::RELEASE_VERSION.is_some(),
            "build the SSH test harness and its client and server with the same ZESS_RELEASE_VERSION"
        );
        Self::new()
    }

    fn command(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new(&self.binary);
        command.arg("session").args(arguments);
        self.with_ssh(command)
    }

    fn with_ssh(&self, mut command: Command) -> Command {
        command
            .args(["--ssh", &self.host, "--ssh-config"])
            .arg(&self.ssh_config);
        command
    }

    fn run(&self, arguments: &[&str]) -> Result<Output> {
        Ok(self.command(arguments).output()?)
    }

    fn json(&self, arguments: &[&str]) -> Result<Value> {
        let output = self.run(arguments)?;
        ensure!(
            output.status.success(),
            "CLI {arguments:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).with_context(|| {
            format!(
                "CLI {arguments:?} did not return JSON: {}",
                String::from_utf8_lossy(&output.stdout)
            )
        })
    }

    fn entries(&self) -> Result<Vec<Value>> {
        let entries = self.json(&["list", "--json"])?;
        Ok(entries
            .as_array()
            .context("session list must return an array")?
            .clone())
    }

    fn connect_operation(&self, operation: ProxyOperation) -> Result<SshConnection> {
        let mut target = SshTarget::new(self.host.clone());
        target.config_file = Some(self.ssh_config.clone());
        let mut connector = SshConnector {
            bootstrap: std::sync::Arc::new(Preinstalled),
            target,
            runner: SystemProcessRunner,
            request: ProxyRequest::new(operation),
        };
        connector
            .connect()
            .map_err(zess_protocol::ConnectionError::into_cause)
    }

    fn protocol(&self, session: &str) -> Result<RemoteWire> {
        let mut connection = self.connect_operation(ProxyOperation::AttachSession {
            session_id: session.to_owned(),
            opening: None,
        })?;
        let version = VersionInfo::new(zess_build::version());
        zess_remote::write_request(
            &mut connection,
            &ClientMessage::Hello {
                version: version.clone(),
            },
        )?;
        let hello: ServerMessage =
            zess_remote::read_request(&mut io::BufReader::new(&mut connection))?;
        let ServerMessage::Hello { version: peer } = hello else {
            anyhow::bail!("missing server hello")
        };
        version.check_compatible(&peer)?;
        connection.set_nonblocking(true)?;
        Ok(RemoteWire {
            connection,
            pending: Vec::new(),
        })
    }

    fn tmux(&self, arguments: &[&str]) -> Result<String> {
        let output = Command::new("tmux")
            .args(["-S", &self.tmux_socket, "-f", "/dev/null"])
            .args(arguments)
            .output()
            .context("this external test requires tmux")?;
        ensure!(
            output.status.success(),
            "tmux {arguments:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?)
    }

    fn connect(&mut self, session: &str, file: Option<&Path>) -> Result<()> {
        let mut command = self.command(&["attach", session]);
        if let Some(file) = file {
            command.arg(file);
        }
        self.connect_terminal(&command)
    }

    fn connect_workspace(&mut self, workspace: &Path, file: &Path) -> Result<()> {
        let mut command = Command::new(&self.binary);
        command
            .arg("attach")
            .arg("--remote-workspace")
            .arg(workspace)
            .arg(file);
        self.connect_terminal(&self.with_ssh(command))
    }

    fn connect_terminal(&mut self, command: &Command) -> Result<()> {
        let args: Vec<_> = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();
        let mut tmux = Command::new("tmux");
        tmux.args(["-S", &self.tmux_socket, "-f", "/dev/null"]);
        if self.pane_started {
            tmux.args(["respawn-pane", "-k", "-t", "ssh:0.0"]);
        } else {
            tmux.args(["new-session", "-d", "-s", "ssh", "-x", "110", "-y", "30"]);
        }
        let output = tmux
            .envs(
                command
                    .get_envs()
                    .filter_map(|(key, value)| value.map(|value| (key, value))),
            )
            .arg(&self.binary)
            .args(args)
            .output()?;
        ensure!(
            output.status.success(),
            "start terminal: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        self.pane_started = true;
        self.tmux(&["set-option", "-t", "ssh", "remain-on-exit", "on"])?;
        Ok(())
    }

    fn screen(&self) -> Result<String> {
        self.tmux(&["capture-pane", "-p", "-t", "ssh:0.0"])
    }

    fn wait_screen(&self, predicate: impl Fn(&str) -> bool) -> Result<String> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let screen = self.screen()?;
            if predicate(&screen) {
                return Ok(screen);
            }
            ensure!(
                Instant::now() < deadline,
                "terminal did not reach the expected state:\n{screen}"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn keys(&self, keys: &[&str]) -> Result<()> {
        let mut arguments = vec!["send-keys", "-t", "ssh:0.0"];
        arguments.extend(keys);
        self.tmux(&arguments)?;
        Ok(())
    }

    fn literal(&self, text: &str) -> Result<()> {
        self.tmux(&["send-keys", "-t", "ssh:0.0", "-l", text])?;
        Ok(())
    }

    fn normal(&self) -> Result<()> {
        self.keys(&["Escape"])?;
        self.wait_screen(|screen| screen.contains(" NOR "))?;
        Ok(())
    }

    fn save(&self) -> Result<()> {
        self.literal(":w")?;
        self.wait_screen(|screen| screen.lines().any(|line| line.starts_with(":w")))?;
        self.keys(&["Enter"])?;
        self.wait_screen(|screen| !screen.contains("[+]"))?;
        Ok(())
    }

    fn detach(&self) -> Result<()> {
        self.keys(&["C-z"])?;
        self.wait_terminal_exit()
    }

    fn wait_terminal_exit(&self) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(15);
        while self
            .tmux(&["display-message", "-p", "-t", "ssh:0.0", "#{pane_dead}"])?
            .trim()
            != "1"
        {
            ensure!(
                Instant::now() < deadline,
                "terminal did not exit:\n{}",
                self.screen()?
            );
            thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }

    fn wait_file(&self, file: &Path, expected: &str) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let actual = std::fs::read_to_string(file)?;
            if actual == expected {
                return Ok(());
            }
            ensure!(
                Instant::now() < deadline,
                "saved file contained {actual:?}, expected {expected:?}:\n{}",
                self.screen()?
            );
            thread::sleep(Duration::from_millis(50));
        }
    }
}

struct RemoteWire {
    connection: SshConnection,
    pending: Vec<u8>,
}

impl RemoteWire {
    fn send(&mut self, message: &Value) -> Result<()> {
        self.connection.set_nonblocking(false)?;
        zess_remote::write_request(&mut self.connection, message)?;
        self.connection.set_nonblocking(true)?;
        Ok(())
    }

    fn receive(&mut self, kind: &str) -> Result<Value> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            while let Some(end) = self.pending.iter().position(|byte| *byte == b'\n') {
                let message: Value =
                    serde_json::from_slice(&self.pending.drain(..=end).collect::<Vec<_>>())?;
                if message["type"] == kind {
                    return Ok(message);
                }
                ensure!(
                    message["type"] != "rejected",
                    "server rejected the protocol request: {message}"
                );
            }
            let mut bytes = [0; 8192];
            match self.connection.read(&mut bytes) {
                Ok(0) => anyhow::bail!("SSH stream closed while waiting for {kind}"),
                Ok(size) => self.pending.extend_from_slice(&bytes[..size]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => return Err(error.into()),
            }
            ensure!(
                self.pending.len() <= zess_protocol::MAX_MESSAGE_BYTES,
                "oversized server message"
            );
            ensure!(
                Instant::now() < deadline,
                "no {kind} response from remote session"
            );
        }
    }
}

impl Drop for RemoteSession {
    fn drop(&mut self) {
        for session in &self.sessions {
            let _ = self.run(&["stop", "--session", session, "--force"]);
        }
        if self.pane_started {
            let _ = self.tmux(&["kill-server"]);
        }
    }
}

#[test]
#[ignore = "requires an isolated localhost SSH fixture through ZESS_TEST_SSH_CONFIG and tmux"]
fn exiting_a_remote_session_waits_for_the_idle_local_ssh_transport() -> Result<()> {
    for command in [":ex", ":q"] {
        exit_remote_session(command)?;
    }
    Ok(())
}

fn exit_remote_session(exit_command: &str) -> Result<()> {
    use zess_ipc::{
        SocketPath, Stream,
        platform::{DaemonControl, NativeDaemonControl},
    };

    let mut fixture = RemoteSession::new()?;
    let workspace = fixture.directory.path().join("exit-workspace");
    std::fs::create_dir(&workspace)?;
    let file = workspace.join("stop.txt");
    std::fs::write(&file, "REMOTE_SESSION_EXIT\n")?;
    let runtime = fixture.directory.path().join("runtime");
    std::fs::create_dir(&runtime)?;
    let session = fixture.json(&[
        "new",
        "--remote-workspace",
        workspace.to_str().unwrap(),
        "--json",
    ])?;
    let id = session["session_id"]
        .as_str()
        .context("session ID missing")?;
    fixture.sessions.push(id.to_owned());
    let mut command = fixture.command(&["attach", id]);
    command.arg(&file).env("XDG_RUNTIME_DIR", &runtime);
    fixture.connect_terminal(&command)?;
    fixture.wait_screen(|screen| screen.contains("REMOTE_SESSION_EXIT"))?;

    let mut sockets = std::fs::read_dir(runtime.join("zess/ssh"))?.filter_map(|entry| {
        let path = entry.ok()?.path();
        (path.extension()? == "sock").then_some(path)
    });
    let path = sockets.next().context("no local SSH transport socket")?;
    assert!(sockets.next().is_none());
    let local = Stream::connect(&SocketPath::private(path))?;
    let process = NativeDaemonControl.watch(&local)?;
    drop(local);

    fixture.literal(exit_command)?;
    fixture.keys(&["Enter"])?;
    fixture.wait_terminal_exit()?;
    let status = fixture.tmux(&[
        "display-message",
        "-p",
        "-t",
        "ssh:0.0",
        "#{pane_dead_status}",
    ])?;
    assert_eq!(status.trim(), "0", "{}", fixture.screen()?);
    assert!(process.wait(Duration::ZERO)?);
    assert!(
        fixture
            .entries()?
            .iter()
            .all(|session| session["session_id"] != id),
        "remote session still exists after {exit_command}"
    );
    fixture.sessions.clear();
    Ok(())
}

#[test]
#[ignore = "requires an isolated localhost SSH fixture through ZESS_TEST_SSH_CONFIG and tmux"]
fn ssh_opens_relative_files_in_the_selected_session() -> Result<()> {
    let mut fixture = RemoteSession::new()?;
    let workspace = fixture.directory.path().join("项目 workspace");
    std::fs::create_dir(&workspace)?;
    let config = workspace.join("init.w");
    std::fs::write(&config, "configure\n  session\n    on-client-exit 'keep\n")?;
    let existing = fixture.json(&[
        "new",
        "team/review",
        "--remote-workspace",
        workspace.to_str().context("workspace is not UTF-8")?,
        "--config",
        config.to_str().context("config path is not UTF-8")?,
        "--json",
    ])?;
    let id = existing["session_id"]
        .as_str()
        .context("session ID missing")?;
    fixture.sessions.push(id.to_owned());

    for (selector, file, content) in [
        (
            vec![workspace.as_os_str()],
            "notes with space",
            "WORKSPACE_FILE",
        ),
        (
            vec!["--session".as_ref(), "team/review".as_ref()],
            "--remote-notes",
            "SESSION_FILE",
        ),
    ] {
        std::fs::write(workspace.join(file), content)?;
        let mut command = Command::new(&fixture.binary);
        command
            .args(["ssh", "--ssh-config"])
            .arg(&fixture.ssh_config)
            .arg(&fixture.host)
            .args(selector)
            .args(["--", file]);
        fixture.connect_terminal(&command)?;
        fixture.wait_screen(|screen| screen.contains(file) && screen.contains(content))?;

        let entries = fixture.entries()?;
        let attached: Vec<_> = entries
            .iter()
            .filter(|entry| entry["attached"] == true)
            .collect();
        assert_eq!(attached.len(), 1);
        assert_eq!(attached[0]["session_id"], id);
        fixture.detach()?;
    }
    Ok(())
}

#[test]
#[ignore = "requires an isolated localhost SSH fixture through ZESS_TEST_SSH_CONFIG and tmux"]
fn ssh_creates_and_attaches_to_a_named_session() -> Result<()> {
    let mut fixture = RemoteSession::new()?;
    let workspace = fixture.directory.path().join("named workspace");
    std::fs::create_dir(&workspace)?;
    let name = "named-create-and-attach";
    let path = "new notes.txt";
    let text = "NAMED_SESSION_CONTENT";
    std::fs::write(workspace.join(path), text)?;
    let config = workspace.join("init.w");
    std::fs::write(&config, "configure\n  session\n    on-client-exit 'keep\n")?;
    fixture.sessions.push(name.to_owned());

    let mut command = Command::new(&fixture.binary);
    command
        .args(["ssh", "--ssh-config"])
        .arg(&fixture.ssh_config)
        .arg(&fixture.host)
        .arg(&workspace)
        .args(["--new", name, "--config"])
        .arg(&config)
        .args(["--", path]);
    fixture.connect_terminal(&command)?;
    fixture.wait_screen(|screen| screen.contains(path) && screen.contains(text))?;
    let entry = fixture
        .entries()?
        .into_iter()
        .find(|entry| entry["name"] == name)
        .context("the newly attached session was not listed")?;
    assert_eq!(entry["workspace"], workspace.to_str().unwrap());
    assert_eq!(entry["attached"], true);

    let duplicate = fixture.connect_operation(ProxyOperation::CreateAndAttach {
        name: name.to_owned(),
        workspace: fixture.directory.path().to_str().unwrap().to_owned(),
        config: None,
    });
    let error = duplicate
        .err()
        .context("duplicate session name was accepted")?;
    assert!(
        error
            .to_string()
            .contains(&format!("a session named {name} already exists")),
        "{error:#}"
    );

    fixture.detach()?;
    fixture.connect(name, None)?;
    fixture.wait_screen(|screen| screen.contains(path) && screen.contains(text))?;
    let reattached = fixture
        .entries()?
        .into_iter()
        .find(|entry| entry["name"] == name)
        .context("the reattached session was not listed")?;
    assert_eq!(reattached["session_id"], entry["session_id"]);
    assert_eq!(reattached["attached"], true);
    fixture.detach()
}

/// The localhost fixture must use an isolated HOME, put a compatible server with a
/// distinct build ID at ~/.cargo/bin/zess, expose a failing zess on PATH, and have no
/// release server cache.
#[test]
#[ignore = "requires an isolated localhost SSH fixture through ZESS_TEST_SSH_CONFIG and tmux"]
fn git_clients_can_edit_over_ssh_with_a_different_installed_build() -> Result<()> {
    ensure!(
        zess_build::BUILD_VERSION.is_some_and(|id| id.starts_with("dev-")),
        "build the SSH test harness and client from Git without ZESS_RELEASE_VERSION"
    );
    let mut fixture = RemoteSession::new()?;
    let installed_version = |fixture: &RemoteSession| -> Result<String> {
        let output = Command::new("ssh")
            .args(["-T", "-o", "ConnectTimeout=5", "-F"])
            .arg(&fixture.ssh_config)
            .arg("--")
            .arg(&fixture.host)
            .arg(r#"test -x "$HOME/.cargo/bin/zess" && command -v zess >/dev/null && ! zess --version && test ! -e "$HOME/.cache/zess/servers" && "$HOME/.cargo/bin/zess" --version"#)
            .output()?;
        ensure!(
            output.status.success(),
            "fixture must have a Cargo-installed zess, a failing zess on PATH, and no release server cache: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    };
    let client = Command::new(&fixture.binary).arg("--version").output()?;
    ensure!(
        client.status.success(),
        "fixture client cannot report its version"
    );
    let client = String::from_utf8(client.stdout)?;
    let installed = installed_version(&fixture)?;
    let build_id = installed
        .strip_prefix("zess ")
        .context("server build ID missing")?;
    ensure!(
        client.trim().starts_with("zess dev-"),
        "fixture client must be a Git build"
    );
    ensure!(
        client.trim() != installed,
        "fixture requires distinct client and server build IDs"
    );
    assert_eq!(fixture.entries()?, Vec::<Value>::new());

    let workspace = fixture.directory.path().join("workspace");
    std::fs::create_dir(&workspace)?;
    let file = workspace.join("notes.txt");
    std::fs::write(&file, "base\n")?;
    let config = workspace.join("init.w");
    std::fs::write(&config, "configure\n  session\n    on-client-exit 'keep\n")?;
    let info = fixture.json(&[
        "new",
        "--remote-workspace",
        workspace.to_str().unwrap(),
        "--config",
        config.to_str().unwrap(),
        "--json",
    ])?;
    let session = info["session_id"].as_str().context("session ID missing")?;
    fixture.sessions.push(session.to_owned());
    assert_eq!(info["build_id"], build_id);
    assert_eq!(info["protocol_version"], PROTOCOL_VERSION);

    let mut command = Command::new(&fixture.binary);
    command
        .arg(format!("ssh://{}{}", fixture.host, workspace.display()))
        .arg(&file)
        .arg("--ssh-config")
        .arg(&fixture.ssh_config);
    fixture.connect_terminal(&command)?;
    fixture.wait_screen(|screen| screen.contains("base") && screen.contains("notes.txt"))?;
    fixture.keys(&["i"])?;
    fixture.wait_screen(|screen| screen.contains(" INS "))?;
    fixture.literal("edited ")?;
    fixture.wait_screen(|screen| screen.contains("edited base"))?;
    fixture.normal()?;
    fixture.save()?;
    fixture.wait_file(&file, "edited base\n")?;
    fixture.detach()?;

    let entries = fixture.entries()?;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["session_id"], session);
    assert_eq!(entries[0]["server_instance"], info["server_instance"]);
    assert_eq!(entries[0]["attached"], false);
    assert_eq!(entries[0]["modified"], false);
    let stopped = fixture.json(&["stop", "--session", session, "--json"])?;
    assert_eq!(stopped["status"], "stopped");
    fixture.sessions.clear();
    assert_eq!(fixture.entries()?, Vec::<Value>::new());
    assert_eq!(installed_version(&fixture)?, installed);
    Ok(())
}

#[test]
#[ignore = "requires an isolated localhost SSH fixture through ZESS_TEST_SSH_CONFIG"]
fn ssh_rejects_a_missing_workspace_promptly_without_creating_a_session() -> Result<()> {
    let fixture = RemoteSession::new_release()?;
    let missing = fixture.directory.path().join("workspace-does-not-exist");
    let started = Instant::now();
    let failed = fixture.connect_operation(ProxyOperation::Attach {
        workspace: missing.to_string_lossy().into_owned(),
        files: Vec::new(),
        config: None,
    });
    let Err(error) = failed else {
        anyhow::bail!("nonexistent workspace unexpectedly attached");
    };
    assert!(
        error
            .chain()
            .any(<dyn std::error::Error>::is::<zess_error::ErrorReport>),
        "{error:#}"
    );
    assert!(
        !fixture
            .entries()?
            .iter()
            .any(|entry| entry["workspace"] == missing.to_str().unwrap())
    );
    ensure!(
        started.elapsed() < Duration::from_secs(30),
        "failed workspace handshake did not return promptly"
    );
    Ok(())
}

/// The SSH server must share this machine's temporary filesystem, isolate its runtime,
/// have the same build of zess on PATH for direct connector checks, and make the
/// matching server artifact available to the CLI deployment flow.
#[test]
#[ignore = "requires an isolated localhost SSH fixture through ZESS_TEST_SSH_CONFIG and tmux"]
#[expect(
    clippy::too_many_lines,
    reason = "The SSH scenario follows the same remote workspace and session through detach, protected stop, undo on reconnect, and replacement."
)]
fn remote_sessions_keep_edits_and_undo_across_terminal_detachment() -> Result<()> {
    let mut fixture = RemoteSession::new_release()?;
    let workspace = fixture.directory.path().join("项目 空格");
    std::fs::create_dir(&workspace)?;
    let file = workspace.join("笔记 空格.txt");
    let config = workspace.join("init.w");
    std::fs::write(&file, "base\n")?;
    std::fs::write(&config, "configure\n  session\n    on-client-exit 'keep\n")?;
    let info = fixture.json(&[
        "new",
        "remote-undo",
        "--remote-workspace",
        workspace.to_str().unwrap(),
        "--config",
        config.to_str().unwrap(),
        "--json",
    ])?;
    let original = info["session_id"]
        .as_str()
        .context("session ID missing")?
        .to_owned();
    fixture.sessions.push(original.clone());
    assert_eq!(info["workspace"], workspace.to_str().unwrap());
    fixture.connect_workspace(&workspace, &file)?;
    fixture.wait_screen(|screen| screen.contains("base") && screen.contains("笔记 空格.txt"))?;
    fixture.keys(&["i"])?;
    fixture.wait_screen(|screen| screen.contains(" INS "))?;
    fixture.literal("REMOTE_EDIT")?;
    fixture.wait_screen(|screen| screen.contains("REMOTE_EDITbase"))?;
    fixture.normal()?;
    fixture.save()?;
    fixture.wait_file(&file, "REMOTE_EDITbase\n")?;
    fixture.keys(&["i"])?;
    fixture.wait_screen(|screen| screen.contains(" INS "))?;
    fixture.literal("UNSAVED")?;
    fixture.wait_screen(|screen| screen.contains("UNSAVED"))?;
    fixture.normal()?;
    fixture.detach()?;
    let entries = fixture.entries()?;
    let retained = entries
        .iter()
        .find(|entry| entry["session_id"] == original)
        .context("detached session disappeared")?;
    assert_eq!(retained["server_instance"], info["server_instance"]);
    assert_eq!(retained["attached"], false);
    assert_eq!(retained["modified"], true);
    assert_eq!(std::fs::read_to_string(&file)?, "REMOTE_EDITbase\n");
    let refused = fixture.run(&["stop", "--session", &original, "--json"])?;
    assert!(!refused.status.success());
    let endpoint_id = info["id"].as_str().context("endpoint ID missing")?;
    let uppercase_endpoint_id = endpoint_id.to_ascii_uppercase();
    assert_ne!(uppercase_endpoint_id, endpoint_id);
    fixture.connect(&uppercase_endpoint_id, None)?;
    let resumed =
        fixture.wait_screen(|screen| screen.contains("UNSAVED") && screen.contains(" NOR "))?;
    assert_eq!(resumed.matches("UNSAVED").count(), 1);
    fixture.keys(&["u"])?;
    fixture
        .wait_screen(|screen| screen.contains("REMOTE_EDITbase") && !screen.contains("UNSAVED"))?;
    fixture.keys(&["u"])?;
    fixture.wait_screen(|screen| screen.contains("base") && !screen.contains("REMOTE_EDIT"))?;
    fixture.save()?;
    fixture.wait_file(&file, "base\n")?;
    fixture.keys(&["i"])?;
    fixture.wait_screen(|screen| screen.contains(" INS "))?;
    fixture.literal("DRAFT")?;
    fixture.wait_screen(|screen| screen.contains("DRAFT"))?;
    fixture.normal()?;
    let restart = [
        "restart",
        "--session",
        &original,
        "--config",
        config.to_str().unwrap(),
        "--json",
    ];
    let refused = fixture.run(&restart)?;
    assert!(!refused.status.success());
    fixture.detach()?;
    let restarted = fixture.json(&restart)?;
    let replacement = restarted["session_id"]
        .as_str()
        .context("replacement session ID missing")?
        .to_owned();
    fixture.sessions.retain(|session| session != &original);
    fixture.sessions.push(replacement.clone());
    assert_ne!(replacement, original);
    assert_ne!(restarted["server_instance"], info["server_instance"]);
    assert_eq!(restarted["workspace"], info["workspace"]);
    assert_eq!(restarted["modified"], true);
    assert_eq!(std::fs::read_to_string(&file)?, "base\n");
    fixture.connect(&replacement, None)?;
    fixture.wait_screen(|screen| screen.contains("DRAFT") && screen.contains("[+]"))?;
    fixture.save()?;
    fixture.detach()?;
    fixture.connect(&original, None)?;
    fixture.wait_screen(|screen| screen.contains(&format!("unknown session: {original}")))?;
    let entries = fixture.entries()?;
    let matching: Vec<_> = entries
        .iter()
        .filter(|entry| entry["workspace"] == info["workspace"])
        .collect();
    assert_eq!(matching.len(), 1);
    assert_eq!(matching[0]["session_id"], replacement);
    let stopped = fixture.json(&["stop", "--session", &replacement, "--json"])?;
    assert_eq!(stopped["status"], "stopped");
    fixture.sessions.retain(|session| session != &replacement);
    assert!(
        !fixture
            .entries()?
            .iter()
            .any(|entry| entry["session_id"] == replacement)
    );
    println!(
        "SSH terminal: saved Unicode path, retained {original}, restored undo, restarted as {replacement}, rejected stale ID, stopped cleanly"
    );
    Ok(())
}

#[test]
#[ignore = "requires an isolated localhost SSH fixture through ZESS_TEST_SSH_CONFIG"]
fn reconnecting_over_ssh_with_the_original_channel_open_preserves_unsaved_edits() -> Result<()> {
    let mut fixture = RemoteSession::new()?;
    let workspace = fixture.directory.path().join("replay workspace");
    std::fs::create_dir(&workspace)?;
    let file = workspace.join("saved.txt");
    std::fs::write(&file, "base\n")?;
    let info = fixture.json(&[
        "new",
        "--remote-workspace",
        workspace.to_str().unwrap(),
        "--json",
    ])?;
    let session = info["session_id"]
        .as_str()
        .context("session ID missing")?
        .to_owned();
    fixture.sessions.push(session.clone());
    let mut first = fixture.protocol(&session)?;
    first.send(&json!({"type":"attach", "client_id":"ssh-replay", "expected_session":session, "files":[file.to_str().unwrap()], "width":80, "height":24}))?;
    let attached = first.receive("attached")?;
    let snapshot = first.receive("snapshot")?;
    let state = &snapshot["state"];
    let view = state["views"]
        .as_array()
        .context("missing views")?
        .iter()
        .find(|view| view["view_id"] == state["focused_view"])
        .context("missing focused view")?;
    first.send(&json!({"type":"document","kind":"read","buffer_id":view["buffer_id"]}))?;
    let document = first.receive("document")?;
    assert_eq!(document["kind"], "snapshot");
    assert_eq!(document["text"], "base\n");
    let edit = json!({"type":"document","kind":"edit","buffer_id":document["buffer_id"],
        "sequence":1,"base_version":document["version"],"changes":[{"start":0,"end":0,"insert":"X"}]});
    first.send(&edit)?;
    let applied = first.receive("document")?;
    assert_eq!(applied["kind"], "applied");
    assert_eq!(applied["sequence"], 1);
    let mut second = fixture.protocol(&session)?;
    second.send(&json!({"type":"attach", "client_id":"ssh-replay", "expected_session":session, "width":80, "height":24}))?;
    let resumed = second.receive("attached")?;
    assert_eq!(resumed["server_instance"], attached["server_instance"]);
    assert_eq!(resumed["context_epoch"], attached["context_epoch"]);
    let rejected = first.receive("rejected")?;
    assert!(
        rejected["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("reconnected"))
    );
    drop(first);
    second.send(&edit)?;
    assert_eq!(second.receive("document")?, applied);
    second.send(&json!({"type":"document","kind":"save","sequence":2,"buffer_id":document["buffer_id"],"version":applied["version"]}))?;
    let saved = second.receive("document")?;
    assert_eq!(saved["kind"], "saved");
    assert_eq!(saved["sequence"], 2);
    assert_eq!(std::fs::read_to_string(&file)?, "Xbase\n");
    drop(second);
    let stopped = fixture.json(&["stop", "--session", &session, "--json"])?;
    assert_eq!(stopped["status"], "stopped");
    fixture.sessions.clear();
    Ok(())
}

struct Preinstalled;

impl zess_remote::ServerBootstrap for Preinstalled {
    fn prepare(
        &self,
        _: &SshTarget,
        _: &dyn zess_platform::ProcessRunner,
    ) -> Result<String, zess_protocol::ConnectionError> {
        Ok("zess remote-proxy".into())
    }
}
