use std::{fs::File, path::PathBuf, sync::Arc};

use anyhow::{Context, Result, bail};
use zess_ipc::{LocalIpc, NativeLocalIpc, SocketPath, framing, platform::take_startup_pipe};
use zess_platform::{FileSystem, NativeFileSystem, NativePlatform, Platform};
use zess_protocol::ConnectionError;
use zess_remote::{SshTarget, StopTarget};
use zess_session::{Session, SessionLifetime};
use zess_text::runtime::{GrammarToolchain, NativeGrammarToolchain};

use crate::server::{DaemonStartup, STARTUP_NOTIFY_ARG, SessionTarget};

mod remote;
pub mod server;
mod session_manager;

enum LocalSessionTarget {
    Workspace {
        workspace: PathBuf,
        endpoint: SocketPath,
        config: Option<PathBuf>,
        connected_endpoint: Option<SocketPath>,
    },
    Session {
        endpoint: SocketPath,
        id: zess_protocol::SessionId,
    },
}

struct SessionConnectionFactory {
    manager: server::SessionManager,
    target: LocalSessionTarget,
}

impl zess_terminal::ConnectionFactory for SessionConnectionFactory {
    fn show_initial_progress(&self) -> bool {
        false
    }

    fn connect(
        &mut self,
        context: &zess_terminal::ConnectionContext,
    ) -> Result<Box<dyn zess_terminal::ConnectionStream>, ConnectionError> {
        let manager = self
            .manager
            .clone()
            .with_cancellation(context.cancellation().clone());
        let (stream, session_id) = match &mut self.target {
            LocalSessionTarget::Session { endpoint, id } => (
                manager
                    .connect(endpoint)
                    .map_err(ConnectionError::retryable)?,
                id.clone(),
            ),
            LocalSessionTarget::Workspace {
                workspace,
                endpoint,
                config,
                connected_endpoint,
            } => {
                if let Some(id) = context.session_id() {
                    let endpoint = connected_endpoint
                        .as_ref()
                        .context("missing endpoint for attached session")
                        .map_err(ConnectionError::non_retryable)?;
                    (
                        manager
                            .connect(endpoint)
                            .map_err(ConnectionError::retryable)?,
                        id.clone(),
                    )
                } else {
                    let (stream, info) =
                        manager.open_workspace(workspace, endpoint, config.as_deref(), &[])?;
                    *connected_endpoint = Some(SocketPath::from(PathBuf::from(info.endpoint)));
                    (stream, info.session_id)
                }
            }
        };
        let process = manager.watch(&stream).map_err(ConnectionError::retryable)?;
        Ok(Box::new(
            zess_terminal::LocalConnection::new(stream, process).with_session_id(session_id),
        ))
    }
}

fn run_args(initial: Vec<String>, startup: &mut Option<File>) -> Result<()> {
    match initial.first().map(String::as_str) {
        Some(zess_terminal::CLIPBOARD_HELPER_ARG) => {
            return zess_terminal::run_clipboard_helper(
                initial.get(1).context("clipboard operation missing")?,
            );
        }
        Some("remote-proxy") => {
            return remote::serve_proxy(
                server::SessionManager::native(),
                Arc::new(NativeFileSystem),
                Arc::new(NativePlatform),
            );
        }
        _ => {}
    }
    #[derive(PartialEq)]
    enum GrammarAction {
        Fetch,
        Build,
    }

    #[derive(PartialEq)]
    enum Mode {
        Edit,
        Attach,
        Server,
        List,
        Stop,
        Restart,
        New,
        Manager,
        Grammar(GrammarAction),
    }

    let mut mode = Mode::Edit;
    let mut workspace = None;
    let mut socket = None;
    let mut config = None;
    let mut files = Vec::new();
    let mut force = false;
    let mut json = false;
    let mut session_id = None;
    let mut session_name = None;
    let mut session_lifetime = SessionLifetime::Retained;
    let mut connect_by_id = false;
    let mut ssh_host = None;
    let mut ssh_port = None;
    let mut ssh_user = None;
    let mut ssh_identity = None;
    let mut ssh_config = None;
    let mut ssh_jump = None;
    let mut remote_workspace = None;
    let mut ssh_address = None;
    let mut arguments = initial.into_iter().peekable();
    if arguments
        .peek()
        .is_some_and(|arg| matches!(arg.as_str(), "server" | "attach" | "session"))
    {
        mode = match arguments.next().as_deref() {
            Some("server") => Mode::Server,
            Some("attach") => Mode::Attach,
            Some("session") => match arguments.next().as_deref() {
                Some("list") => Mode::List,
                Some("manager") => Mode::Manager,
                Some("new") => Mode::New,
                Some("attach") => {
                    connect_by_id = true;
                    Mode::Attach
                }
                Some("stop") => Mode::Stop,
                Some("restart") => Mode::Restart,
                _ => bail!("usage: zess session manager|list|new|attach|stop|restart [OPTIONS]"),
            },
            _ => unreachable!(),
        };
    }
    if mode == Mode::Server
        && arguments
            .peek()
            .is_some_and(|arg| matches!(arg.as_str(), "start" | "list" | "stop" | "restart"))
    {
        bail!("use zess session new|list|stop|restart");
    }
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--help" | "-h" => {
                println!(
                    "Zess — terminal editor with Wisp plugins\n\nUsage: zess [OPTIONS] [FILES...]\n       zess ssh://[USER@]HOST[:PORT]/WORKSPACE\n       zess session manager [--workspace DIR] [--config FILE]\n       zess session new [NAME] [OPTIONS]\n       zess session list [OPTIONS]\n       zess session attach [NAME|ID] [OPTIONS]\n       zess session stop [NAME|ID] [OPTIONS]\n       zess session restart [NAME|ID] [OPTIONS]\n\nOptions: --workspace DIR, --config FILE, --ssh HOST, --json\nCtrl-z detaches; :q exits when only a clean scratch remains.\nRestart creates a fresh session and resets open buffers, layout and undo history.\nRelease clients deploy matching SSH servers. Development clients use a compatible Zess installed on the SSH host."
                );
                return Ok(());
            }
            "--version" | "-V" => {
                println!("zess {}", zess_build::version());
                return Ok(());
            }
            "--json" => json = true,
            "--session" => {
                if session_id
                    .replace(arguments.next().context("--session needs an ID")?)
                    .is_some()
                {
                    bail!("select a session once, by ID or --session");
                }
            }
            "--ssh" => {
                ssh_host = Some(
                    arguments
                        .next()
                        .context("--ssh needs a host or SSH alias")?,
                )
            }
            "--ssh-port" => {
                ssh_port = Some(
                    arguments
                        .next()
                        .context("--ssh-port needs a port")?
                        .parse()
                        .context("invalid SSH port")?,
                )
            }
            "--ssh-user" => ssh_user = Some(arguments.next().context("--ssh-user needs a user")?),
            "--ssh-identity" => {
                ssh_identity = Some(PathBuf::from(
                    arguments.next().context("--ssh-identity needs a path")?,
                ))
            }
            "--ssh-config" => {
                ssh_config = Some(PathBuf::from(
                    arguments.next().context("--ssh-config needs a path")?,
                ))
            }
            "--ssh-jump" => ssh_jump = Some(arguments.next().context("--ssh-jump needs a host")?),
            "--remote-workspace" => {
                let path = arguments
                    .next()
                    .context("--remote-workspace needs a path")?;
                if remote_workspace.replace(path).is_some() {
                    bail!("select a remote workspace once");
                }
            }
            "--pending-attach" if mode == Mode::Server => {
                session_lifetime = SessionLifetime::Pending;
            }
            "--session-name" if mode == Mode::Server => {
                session_name = Some(arguments.next().context("--session-name needs a name")?)
            }
            "--workspace" => {
                if workspace.is_some() {
                    bail!("select a workspace once");
                }
                workspace = Some(PathBuf::from(
                    arguments.next().context("--workspace needs a directory")?,
                ));
            }
            "--socket" => {
                let path = arguments.next().context("--socket needs a path")?;
                if socket
                    .replace(SocketPath::from(PathBuf::from(path)))
                    .is_some()
                {
                    bail!("select a socket once");
                }
            }
            "--config" => {
                config = Some(PathBuf::from(
                    arguments.next().context("--config needs a file")?,
                ))
            }
            "--grammar" => {
                if mode != Mode::Edit {
                    bail!("--grammar cannot be combined with another mode");
                }
                let action = match arguments.next().as_deref() {
                    Some("fetch") => GrammarAction::Fetch,
                    Some("build") => GrammarAction::Build,
                    _ => bail!("usage: zess --grammar fetch|build [GRAMMARS...]"),
                };
                mode = Mode::Grammar(action);
            }
            "--force" if matches!(mode, Mode::Stop | Mode::Restart) => force = true,
            "--" => {
                files.extend(arguments.map(PathBuf::from));
                break;
            }
            _ if argument.starts_with("ssh://") => {
                if ssh_address.replace(argument).is_some() {
                    bail!("only one SSH address may be specified");
                }
            }
            _ if argument.starts_with('-') => bail!("unknown option {argument}"),
            _ => files.push(PathBuf::from(argument)),
        }
    }
    if mode == Mode::Manager {
        if json
            || !files.is_empty()
            || socket.is_some()
            || session_id.is_some()
            || ssh_address.is_some()
            || ssh_host.is_some()
            || ssh_port.is_some()
            || ssh_user.is_some()
            || ssh_identity.is_some()
            || ssh_config.is_some()
            || ssh_jump.is_some()
            || remote_workspace.is_some()
        {
            bail!("usage: zess session manager [--workspace DIR] [--config FILE]");
        }
        let workspace = match workspace {
            Some(path) => path,
            None => NativePlatform.current_dir()?,
        };
        let config = config.or_else(|| default_config(&NativeFileSystem, &NativePlatform));
        return session_manager::run(server::SessionManager::native(), workspace, config);
    }
    let workspace_given = workspace.is_some();
    if let Some(address) = ssh_address.as_deref() {
        let address = remote::SshAddress::parse(address)?;
        if ssh_host.as_deref().is_some_and(|host| host != address.host)
            || ssh_user
                .as_deref()
                .zip(address.user)
                .is_some_and(|(explicit, parsed)| explicit != parsed)
            || ssh_port
                .zip(address.port)
                .is_some_and(|(explicit, parsed)| explicit != parsed)
        {
            bail!("SSH address conflicts with explicit SSH options");
        }
        if remote_workspace
            .as_deref()
            .is_some_and(|path| path != address.workspace)
            || workspace
                .as_ref()
                .is_some_and(|path| path.to_str() != Some(address.workspace))
        {
            bail!("SSH address conflicts with the specified workspace");
        }
        ssh_host = Some(address.host.to_owned());
        ssh_user = ssh_user.or_else(|| address.user.map(str::to_owned));
        ssh_port = ssh_port.or(address.port);
        remote_workspace = Some(address.workspace.to_owned());
    }
    if connect_by_id && session_id.is_none() && !files.is_empty() {
        session_id = Some(remote::path_string(&files.remove(0))?);
    }
    if mode == Mode::Edit && session_id.is_some() {
        mode = Mode::Attach;
    }
    let workspace_selected = || workspace_given || remote_workspace.is_some();
    let management_id = if matches!(mode, Mode::Stop | Mode::Restart) {
        if files.len() > 1 || (session_id.is_some() && !files.is_empty()) {
            bail!("select a session once, by ID or --session");
        }
        let session_id = match files.first() {
            Some(path) => Some(path.to_str().context("session ID must be UTF-8")?),
            None => session_id.as_deref(),
        };
        if mode == Mode::Stop {
            let selectors = usize::from(workspace_selected())
                + usize::from(socket.is_some())
                + usize::from(session_id.is_some());
            if selectors > 1 || config.is_some() {
                bail!("usage: zess session stop [ID | --workspace DIR | --socket PATH] [--force]");
            }
        } else if session_id.is_some() && socket.is_some() {
            bail!("select a session once, by ID or --socket");
        }
        session_id
    } else {
        None
    };
    if let Some(ssh_host) = ssh_host {
        if socket.is_some() || matches!(mode, Mode::Grammar(_)) {
            bail!("SSH sessions select their remote endpoint by workspace or --session");
        }
        let mut target = SshTarget::new(ssh_host);
        target.port = ssh_port;
        target.user = ssh_user;
        target.identity_file = ssh_identity;
        target.config_file = ssh_config;
        target.jump_host = ssh_jump;
        let filesystem = Arc::new(NativeFileSystem);
        let host = Arc::new(NativePlatform);
        let bootstrap: Arc<dyn zess_remote::ServerBootstrap> =
            if zess_build::RELEASE_VERSION.is_some() {
                Arc::new(zess_remote::SshBootstrap {
                    artifacts: Arc::new(zess_remote::GithubReleaseArtifacts::new(
                        env!("CARGO_PKG_REPOSITORY")
                            .strip_prefix("https://github.com/")
                            .context("repository must be on GitHub")?
                            .trim_end_matches(".git"),
                        filesystem.clone(),
                        host.clone(),
                    )),
                    filesystem: filesystem.clone(),
                })
            } else {
                Arc::new(zess_remote::InstalledSshBootstrap)
            };
        let remote = remote::RemoteOptions { target, bootstrap };
        let remote_workspace_given = workspace_selected();
        if let Some(remote_workspace) = &remote_workspace
            && workspace
                .as_ref()
                .is_some_and(|path| path.to_str() != Some(remote_workspace))
        {
            bail!("--workspace conflicts with --remote-workspace");
        }
        let workspace = remote_workspace
            .or_else(|| workspace.map(|path| path.to_string_lossy().into_owned()))
            .unwrap_or_else(|| ".".to_owned());
        let config = config.as_deref().map(remote::path_string).transpose()?;
        let paths = files
            .iter()
            .map(|path| remote::path_string(path))
            .collect::<Result<Vec<_>>>()?;
        return match mode {
            Mode::List => {
                let sessions = remote.sessions()?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&sessions)?);
                } else {
                    print_sessions(&sessions);
                }
                Ok(())
            }
            Mode::Stop => {
                let target = match management_id {
                    Some(id) => StopTarget::Session(id.to_owned()),
                    None => StopTarget::Workspace(workspace),
                };
                remote.stop(target, force)?;
                if json {
                    println!(
                        "{}",
                        serde_json::to_string(&remote::ProxyResponse::Stopped)?
                    );
                } else {
                    println!("Stopped remote session.");
                }
                Ok(())
            }
            Mode::New | Mode::Server => {
                if paths.len() > 1 {
                    bail!("usage: zess session new [NAME]");
                }
                let name = paths.into_iter().next();
                let session = remote.create(workspace, config, Vec::new(), name)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&session)?);
                } else {
                    print_sessions(&[session]);
                }
                Ok(())
            }
            Mode::Restart => {
                let workspace = if management_id.is_some() && !remote_workspace_given {
                    None
                } else {
                    Some(workspace)
                };
                let session =
                    remote.restart(management_id.map(str::to_owned), workspace, config, force)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&session)?);
                } else {
                    print_sessions(&[session]);
                }
                Ok(())
            }
            Mode::Edit | Mode::Attach => {
                let selection = if let Some(id) = session_id {
                    remote::RemoteSelection::Session(id)
                } else {
                    remote::RemoteSelection::Workspace {
                        workspace,
                        config,
                        attach_only: mode == Mode::Attach,
                    }
                };
                let factory = remote.connection_factory(
                    selection,
                    Arc::new(NativeLocalIpc),
                    host.current_exe()?,
                );
                zess_terminal::run_connection(factory, &files)
            }
            Mode::Manager | Mode::Grammar(_) => unreachable!(),
        };
    }
    if ssh_port.is_some()
        || ssh_user.is_some()
        || ssh_identity.is_some()
        || ssh_config.is_some()
        || ssh_jump.is_some()
        || remote_workspace.is_some()
    {
        bail!("SSH connection options require --ssh HOST");
    }
    if let Mode::Grammar(action) = mode {
        if workspace_given || socket.is_some() || config.is_some() {
            bail!("usage: zess --grammar fetch|build [GRAMMARS...]");
        }
        let names = files
            .iter()
            .map(|name| {
                name.to_str()
                    .context("grammar name must be UTF-8")
                    .map(str::to_owned)
            })
            .collect::<Result<Vec<_>>>()?;
        let progress = |action: &str, name: &str| println!("{action}: {name}");
        let grammars =
            NativeGrammarToolchain::new(Arc::new(NativePlatform), Arc::new(NativeFileSystem));
        let directory = match action {
            GrammarAction::Fetch => grammars.fetch(None, &names, &progress)?,
            GrammarAction::Build => grammars.build(None, &names, &progress)?,
        };
        println!("Syntax runtime: {}", directory.display());
        return Ok(());
    }
    let manager = server::SessionManager::native();
    if mode == Mode::List {
        if !files.is_empty() || config.is_some() || workspace_given {
            bail!("usage: zess session list [--socket PATH]");
        }
        let entries = if let Some(socket) = &socket {
            vec![manager.inspect(socket)?]
        } else {
            manager.entries()?
        };
        if json {
            println!("{}", serde_json::to_string_pretty(&entries)?);
        } else {
            print_sessions(&entries);
        }
        return Ok(());
    }
    let filesystem = NativeFileSystem;
    let host = NativePlatform;
    let mut workspace = match workspace {
        Some(path) => path,
        None => host.current_dir()?,
    };
    if mode == Mode::Stop {
        let target = if let Some(id) = management_id {
            manager.resolve(id)?
        } else if let Some(socket) = socket {
            SessionTarget::Endpoint(socket)
        } else {
            SessionTarget::Endpoint(
                manager.endpoint_for_workspace(
                    &filesystem
                        .canonicalize(&workspace)
                        .context("open workspace directory")?,
                )?,
            )
        };

        manager.stop_target(&target, force)?;
        if json {
            println!(
                "{}",
                serde_json::to_string(&remote::ProxyResponse::Stopped)?
            );
            return Ok(());
        }
        println!("Stopped server at {}", target.endpoint().display());
        return Ok(());
    }
    if mode == Mode::Restart {
        let explicit_target = management_id.is_some() || socket.is_some();
        let workspace = if workspace_given || !explicit_target {
            Some(
                filesystem
                    .canonicalize(&workspace)
                    .context("open workspace directory")?,
            )
        } else {
            None
        };
        let target = if let Some(id) = management_id {
            manager.resolve(id)?
        } else if let Some(socket) = socket {
            SessionTarget::Endpoint(socket)
        } else {
            SessionTarget::Endpoint(manager.endpoint_for_workspace(workspace.as_deref().unwrap())?)
        };
        eprintln!(
            "Restart creates a fresh session; open buffers, layout and undo history are reset{}.",
            if force {
                "; unsaved changes will be discarded"
            } else {
                ""
            }
        );
        let session = manager.restart_target(
            &target,
            workspace.as_deref(),
            config
                .or_else(|| default_config(&filesystem, &host))
                .as_deref(),
            force,
            management_id,
        )?;
        if json {
            println!("{}", serde_json::to_string_pretty(&session)?);
        } else {
            print_sessions(&[session]);
        }
        return Ok(());
    }
    if mode == Mode::Edit
        && !workspace_given
        && files.first().is_some_and(|path| {
            filesystem
                .metadata(path)
                .is_ok_and(|metadata| metadata.is_dir())
        })
    {
        for path in &mut files {
            if path.is_relative() {
                *path = workspace.join(&*path);
            }
        }
        workspace = filesystem
            .canonicalize(&files[0])
            .context("open workspace directory")?;
        files[0] = workspace.clone();
    }
    let mut workspace = filesystem
        .canonicalize(&workspace)
        .context("open workspace directory")?;
    let socket_given = socket.is_some();
    let mut selected_session = None;
    let socket = match (session_id, socket) {
        (Some(id), None) => {
            let target = manager.resolve(&id)?;
            let info = manager.inspect_target(&target)?;
            workspace = PathBuf::from(&info.workspace);
            selected_session = Some(info.session_id);
            target.endpoint().clone()
        }
        (Some(_), Some(_)) => bail!("--session cannot be combined with --socket"),
        (None, Some(path)) => path,
        (None, None) => manager.endpoint_for_workspace(&workspace)?,
    };
    let config = config.or_else(|| default_config(&filesystem, &host));
    if mode == Mode::Server {
        NativeLocalIpc.prepare(&socket)?;
        let mut session = Session::new(workspace, &files, config)?;
        if let Some(name) = session_name {
            session.set_name(name);
        }
        let notify_startup = startup.is_some();
        let mut on_ready = |status| {
            if let Some(mut pipe) = startup.take() {
                framing::write(&mut pipe, &DaemonStartup::Ok(status))?;
            }
            Ok(())
        };
        return zess_session::serve_with_platform_on_ready(
            &NativeLocalIpc,
            &socket,
            session,
            &host,
            session_lifetime,
            notify_startup.then_some(&mut on_ready),
        );
    }
    if mode == Mode::New {
        if files.len() > 1 {
            bail!("usage: zess session new [NAME]");
        }
        let name = files
            .first()
            .map(|path| path.to_str().context("session name must be UTF-8"))
            .transpose()?;
        let session = manager.create(&workspace, config.as_deref(), &[], name)?;
        if json {
            println!("{}", serde_json::to_string_pretty(&session)?);
        } else {
            print_sessions(&[session]);
        }
        return Ok(());
    }

    let target = if let Some(id) = selected_session {
        LocalSessionTarget::Session {
            endpoint: socket,
            id,
        }
    } else if mode == Mode::Attach && socket_given {
        let id = manager.inspect(&socket)?.session_id;
        LocalSessionTarget::Session {
            endpoint: socket,
            id,
        }
    } else {
        let sessions = manager.workspace_sessions(&workspace)?;
        if mode == Mode::Edit && sessions.is_empty() {
            LocalSessionTarget::Workspace {
                workspace: workspace.clone(),
                endpoint: socket,
                config,
                connected_endpoint: None,
            }
        } else {
            let session = match sessions.as_slice() {
                [] => bail!("no session exists for {}", workspace.display()),
                [session] => session,
                _ => select_session(&sessions)?,
            };
            manager.check_protocol(&session.version)?;
            LocalSessionTarget::Session {
                endpoint: SocketPath::from(PathBuf::from(&session.endpoint)),
                id: session.session_id.clone(),
            }
        }
    };
    let files = files
        .into_iter()
        .map(|path| {
            if path.is_absolute() {
                path
            } else {
                workspace.join(path)
            }
        })
        .collect::<Vec<_>>();
    zess_terminal::run_connection(SessionConnectionFactory { manager, target }, &files)
}

fn select_session(sessions: &[server::SessionInfo]) -> Result<&server::SessionInfo> {
    use std::io::Write;
    eprintln!("Multiple sessions are available:");
    for (index, session) in sessions.iter().enumerate() {
        eprintln!(
            "  {}: {} ({})",
            index + 1,
            session.name.as_deref().unwrap_or("unnamed"),
            session.id
        );
    }
    eprint!("Select a session: ");
    std::io::stderr().flush()?;
    let mut input = String::new();
    std::io::stdin().read_line(&mut input)?;
    let index: usize = input.trim().parse().context("enter a session number")?;
    sessions
        .get(index.wrapping_sub(1))
        .context("invalid session number")
}

fn default_config(filesystem: &dyn FileSystem, host: &dyn Platform) -> Option<PathBuf> {
    let base = host.user_dirs().ok()?.config;
    ["init.w", "init.wisp"]
        .into_iter()
        .map(|name| base.join("zess").join(name))
        .find(|path| {
            filesystem
                .metadata(path)
                .is_ok_and(|metadata| metadata.is_file())
        })
}

fn print_sessions(sessions: &[server::SessionInfo]) {
    println!("NAME\tID\tSESSION\tVERSION\tPID\tCLIENT\tMODIFIED\tWORKSPACE");
    for session in sessions {
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            session.name.as_deref().unwrap_or("-"),
            session.id,
            session.session_id.0,
            session.version.build_id,
            session.pid,
            if session.attached {
                "attached"
            } else {
                "detached"
            },
            if session.modified { "yes" } else { "no" },
            session.workspace
        );
    }
}

pub fn run() -> Result<()> {
    anyhow::ensure!(
        cfg!(any(target_os = "linux", windows)),
        "Zess supports Linux and Windows"
    );
    let mut initial = std::env::args().skip(1).collect::<Vec<_>>();
    if let Some(endpoint) = std::env::var_os("ZESS_SSH_ASKPASS_ENDPOINT") {
        let hint = std::env::var("SSH_ASKPASS_PROMPT").ok();
        let answer = zess_remote::run_askpass(
            &NativeLocalIpc,
            &SocketPath::from(PathBuf::from(endpoint)),
            initial.first().cloned().unwrap_or_default(),
            hint.as_deref(),
        )?;
        if let Some(answer) = answer {
            println!("{answer}");
            return Ok(());
        }
        std::process::exit(1);
    }
    let mut startup = if initial.first().is_some_and(|arg| arg == "server")
        && initial.get(1).is_some_and(|arg| arg == STARTUP_NOTIFY_ARG)
    {
        initial.remove(1);
        Some(take_startup_pipe().context("open daemon startup pipe")?)
    } else {
        None
    };
    let result = run_args(initial, &mut startup);
    if let Err(error) = &result
        && let Some(mut startup) = startup
    {
        let _ = framing::write(&mut startup, &DaemonStartup::Err(format!("{error:#}")));
    }
    result
}
