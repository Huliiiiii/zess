use std::{
    fs::File,
    io::{Read, Seek},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use zess_error::ErrorReport;
use zess_ipc::{LocalIpc, NativeLocalIpc, SocketPath, framing, platform::take_startup_pipe};
use zess_platform::{FileSystem, NativeFileSystem, NativePlatform, Platform};
use zess_protocol::ConnectionError;
use zess_remote::{SessionReplacement, SshTarget, StopTarget};
use zess_session::Session;
use zess_text::{HelixSyntaxProvider, runtime::NativeGrammarToolchain};

use crate::cli::{Command, EditorArgs, GrammarAction, Mode, SSH_USAGE, SshCommand};
use crate::server::{DaemonStartup, STARTUP_NOTIFY_ARG, SessionTarget};

mod cli;
mod remote;
mod restart;
pub mod server;
mod session_manager;

enum LocalSessionTarget {
    Workspace {
        workspace: PathBuf,
        endpoint: SocketPath,
        connected_endpoint: Option<SocketPath>,
    },
    Session {
        endpoint: SocketPath,
        id: zess_protocol::SessionId,
    },
    Resume {
        endpoint: SocketPath,
        id: zess_protocol::SessionId,
    },
    Create {
        endpoint: SocketPath,
        workspace: PathBuf,
        name: Option<String>,
        config: Option<PathBuf>,
    },
}

impl LocalSessionTarget {
    fn connected_endpoint(&self) -> Result<&SocketPath> {
        match self {
            Self::Session { endpoint, .. }
            | Self::Resume { endpoint, .. }
            | Self::Create { endpoint, .. } => Ok(endpoint),
            Self::Workspace {
                connected_endpoint, ..
            } => connected_endpoint
                .as_ref()
                .context("missing endpoint for attached session"),
        }
    }
}

struct SessionConnectionFactory {
    manager: server::SessionManager,
    target: LocalSessionTarget,
    entry: restart::Entry,
}

impl From<&server::SessionInfo> for SessionReplacement {
    fn from(info: &server::SessionInfo) -> Self {
        Self {
            session_id: info.session_id.clone(),
            name: info.name.clone(),
            workspace: info.workspace.clone(),
            protocol_version: info.version.protocol_version,
            attached: info.attached,
            modified: info.modified,
        }
    }
}

fn confirm_replacement(
    location: &str,
    context: &zess_terminal::ConnectionContext,
    session: &SessionReplacement,
) -> Result<bool, ConnectionError> {
    let label = session.name.as_ref().map_or_else(
        || session.session_id.0.clone(),
        |name| format!("{name} ({})", session.session_id.0),
    );
    let state = match (session.attached, session.modified) {
        (true, true) => "The session has an attached terminal and unsaved changes.",
        (true, false) => "The session has an attached terminal.",
        (false, true) => "The session has unsaved changes.",
        (false, false) => "The session did not shut down automatically.",
    };
    context
        .confirm(format!(
            "Force restart {location} session?\nSession {label}\nWorkspace {}\nThe session uses protocol {}. {state}\n{} disconnects terminals and discards unsaved changes.\n{} keeps this session.\nTo open another, run `zess session new NAME` in the workspace on the server.",
            session.workspace, session.protocol_version, zess_ui::KeyLabel("Y"), zess_ui::KeyLabel("N"),
        ))
        .map_err(ConnectionError::non_retryable)
}

impl zess_terminal::ConnectionFactory for SessionConnectionFactory {
    fn prepare_restart(
        &self,
        session: &zess_protocol::SessionId,
        client_id: &str,
    ) -> Result<zess_terminal::RestartLauncher> {
        restart::Route::Local {
            endpoint: self.target.connected_endpoint()?.as_path().to_owned(),
        }
        .prepare(&self.entry, session, client_id)
    }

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
        let config = self.entry.config.as_deref();
        let confirm =
            |info: &server::SessionInfo| confirm_replacement("local", context, &info.into());
        let (stream, session_id) = if let Some(id) = context.session_id() {
            let endpoint = self
                .target
                .connected_endpoint()
                .map_err(ConnectionError::non_retryable)?;
            (
                manager
                    .connect(endpoint)
                    .map_err(ConnectionError::retryable)?,
                id.clone(),
            )
        } else {
            match &mut self.target {
                LocalSessionTarget::Resume { endpoint, id } => (
                    manager
                        .connect(endpoint)
                        .map_err(ConnectionError::retryable)?,
                    id.clone(),
                ),
                LocalSessionTarget::Create {
                    endpoint,
                    workspace,
                    name,
                    config,
                } => {
                    let (stream, info) = manager
                        .start_pending(workspace, endpoint, config.as_deref(), &[], name.as_deref())
                        .map_err(|error| error.context(restart::SESSION_STOPPED))?;
                    (stream, info.session_id)
                }
                LocalSessionTarget::Session { endpoint, id } => {
                    let target = SessionTarget::Instance {
                        endpoint: endpoint.clone(),
                        id: id.clone(),
                    };
                    let selected = manager.connect_or_replace_selected(&target, config, confirm)?;
                    *id = selected.info.session_id;
                    return Ok(Box::new(
                        zess_terminal::LocalConnection::new(selected.stream, selected.process)
                            .with_session_id(id.clone()),
                    ));
                }
                LocalSessionTarget::Workspace {
                    workspace,
                    endpoint,
                    connected_endpoint,
                } => {
                    let (stream, info) = manager.open_workspace_with_confirmation(
                        workspace,
                        endpoint,
                        config,
                        &[],
                        confirm,
                    )?;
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

fn remote_options(mut target: SshTarget) -> Result<remote::RemoteOptions> {
    if let Some(identity) = &mut target.identity_file
        && !identity.as_os_str().as_encoded_bytes().starts_with(b"~")
    {
        *identity = std::path::absolute(identity.as_path())?;
    }
    if let Some(config) = &mut target.config_file
        && config.as_os_str() != "none"
    {
        *config = std::path::absolute(config.as_path())?;
    }
    let target = if let Ok(dirs) = NativePlatform.user_dirs() {
        target.with_bootstrap_cache(dirs.cache.join("zess/ssh"))
    } else {
        target
    };
    let bootstrap: Arc<dyn zess_remote::ServerBootstrap> = if zess_build::RELEASE_VERSION.is_some()
    {
        let filesystem = Arc::new(NativeFileSystem);
        Arc::new(zess_remote::SshBootstrap {
            artifacts: Arc::new(zess_remote::GithubReleaseArtifacts::new(
                env!("CARGO_PKG_REPOSITORY")
                    .strip_prefix("https://github.com/")
                    .context("repository must be on GitHub")?
                    .trim_end_matches(".git"),
                filesystem.clone(),
                Arc::new(NativePlatform),
            )),
            filesystem,
        })
    } else {
        Arc::new(zess_remote::InstalledSshBootstrap)
    };
    Ok(remote::RemoteOptions { target, bootstrap })
}

fn connect_remote(
    remote: remote::RemoteOptions,
    selection: remote::RemoteSelection,
    files: &[PathBuf],
) -> Result<()> {
    let entry = restart::Entry {
        workspace: NativePlatform
            .current_dir()
            .unwrap_or_else(|_| PathBuf::from(".")),
        config: default_config(&NativeFileSystem, &NativePlatform),
        return_to: restart::ReturnTo::Shell,
    };
    let launcher = session_manager::Launcher::local(server::SessionManager::native(), entry);
    let factory = remote_session(remote, selection, &launcher)?;
    zess_terminal::run_with_session_menu(Box::new(factory), files, &launcher)
}

fn remote_session(
    remote: remote::RemoteOptions,
    selection: remote::RemoteSelection,
    launcher: &session_manager::Launcher,
) -> Result<remote::RemoteConnectionFactory> {
    let config = selection.config().map(str::to_owned);
    let ipc = Arc::new(NativeLocalIpc);
    let program = NativePlatform.installed_executable()?;
    let factory = remote.clone().connection_factory(
        selection,
        ipc.clone(),
        program.clone(),
        launcher.entry.clone(),
    );
    launcher.add_remote(remote, config, ipc, program);
    Ok(factory)
}

#[derive(Default)]
struct Startup {
    pipe: Option<File>,
    restore: Option<PathBuf>,
}

fn save_recovery(mut handoff: File) -> Result<PathBuf> {
    handoff.rewind()?;
    let mut recovery = tempfile::Builder::new()
        .prefix("zess-recovery-")
        .suffix(".json")
        .tempfile()?;
    std::io::copy(&mut handoff, recovery.as_file_mut())?;
    recovery.as_file().sync_all()?;
    let (_, path) = recovery.keep()?;
    Ok(path)
}

fn serve_editor(
    workspace: PathBuf,
    socket: &SocketPath,
    files: &[PathBuf],
    config: Option<PathBuf>,
    session_name: Option<String>,
    session_lifetime: zess_session::SessionLifetime,
    startup: &mut Startup,
) -> Result<()> {
    NativeLocalIpc.prepare(socket)?;
    let mut session = Session::new(workspace, files, config)?;
    if let Some(name) = session_name {
        session.set_name(name);
    }
    let (predecessor, mut recovery) = if let Some(path) = &startup.restore {
        let manager = server::SessionManager::native();
        let predecessor = manager.watch(&manager.connect(socket)?)?;
        let handoff = File::open(path).context("read restart workspace")?;
        zess_session::restore_restart(&mut session, &handoff)?;
        (Some(predecessor), session.modified().then_some(handoff))
    } else {
        (None, None)
    };

    let mut previous_exited = false;
    let mut notify = |status| {
        if let Some(mut pipe) = startup.pipe.take() {
            framing::write(&mut pipe, &DaemonStartup::Ok(status))?;
        }
        if let Some(process) = &predecessor {
            anyhow::ensure!(
                process.wait(std::time::Duration::from_secs(15))?,
                "previous session did not exit after restart"
            );
            previous_exited = true;
        }
        Ok(())
    };
    let mut published = |_| {
        drop(recovery.take());
        Ok(())
    };
    let mut callbacks = zess_session::ServerCallbacks {
        restart: Some(server::SessionManager::prepare_replacement),
        on_prepared: None,
        on_ready: None,
    };
    if predecessor.is_some() {
        callbacks.on_prepared = Some(&mut notify);
        callbacks.on_ready = Some(&mut published);
    } else {
        callbacks.on_ready = Some(&mut notify);
    }
    let result = zess_session::serve_with_restart(
        &NativeLocalIpc,
        socket,
        session,
        &NativePlatform,
        session_lifetime,
        callbacks,
    );
    if previous_exited && let Some(handoff) = recovery {
        return result.with_context(|| match save_recovery(handoff) {
            Ok(path) => format!("Recover unsaved documents from {}", path.display()),
            Err(error) => format!("Could not preserve unsaved documents after restart: {error:#}"),
        });
    }
    result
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

fn local_editor_target(
    manager: &server::SessionManager,
    mode: &Mode,
    workspace: &std::path::Path,
    socket: SocketPath,
    socket_given: bool,
    selected_session: Option<zess_protocol::SessionId>,
) -> Result<LocalSessionTarget> {
    let target = if let Some(id) = selected_session {
        LocalSessionTarget::Session {
            endpoint: socket,
            id,
        }
    } else if *mode == Mode::Attach && socket_given {
        let id = manager.inspect(&socket)?.session_id;
        LocalSessionTarget::Session {
            endpoint: socket,
            id,
        }
    } else {
        let sessions = manager.workspace_sessions(workspace)?;
        if *mode == Mode::Edit && sessions.is_empty() {
            LocalSessionTarget::Workspace {
                workspace: workspace.to_owned(),
                endpoint: socket,
                connected_endpoint: None,
            }
        } else {
            let session = match sessions.as_slice() {
                [] => bail!("no session exists for {}", workspace.display()),
                [session] => session,
                _ => select_session(&sessions)?,
            };
            LocalSessionTarget::Session {
                endpoint: SocketPath::from(PathBuf::from(&session.endpoint)),
                id: session.session_id.clone(),
            }
        }
    };
    Ok(target)
}

fn management_session_id<'a>(
    mode: &Mode,
    files: &'a [PathBuf],
    session_id: Option<&'a str>,
    workspace_selected: bool,
    socket: Option<&SocketPath>,
    config: Option<&Path>,
) -> Result<Option<&'a str>> {
    if !matches!(mode, Mode::Stop | Mode::Restart) {
        return Ok(None);
    }
    if files.len() > 1 || (session_id.is_some() && !files.is_empty()) {
        bail!("select a session once, by ID or --session");
    }
    let session_id = match files.first() {
        Some(path) => Some(path.to_str().context("session ID must be UTF-8")?),
        None => session_id,
    };
    if *mode == Mode::Stop {
        let selectors = usize::from(workspace_selected)
            + usize::from(socket.is_some())
            + usize::from(session_id.is_some());
        if selectors > 1 || config.is_some() {
            bail!("usage: zess session stop [ID | --workspace DIR | --socket PATH] [--force]");
        }
    } else if session_id.is_some() && socket.is_some() {
        bail!("select a session once, by ID or --socket");
    }
    Ok(session_id)
}

#[expect(
    clippy::too_many_lines,
    reason = "The remote entry point resolves SSH and session options once before routing each mode to its management operation or editor attachment."
)]
fn run_remote_editor(args: EditorArgs, ssh_host: String) -> Result<()> {
    let EditorArgs {
        mode,
        workspace,
        socket,
        config,
        files,
        force,
        json,
        session_id,
        ssh_options,
        remote_workspace,
        ..
    } = args;
    let remote_workspace_given = workspace.is_some() || remote_workspace.is_some();
    let management_id = management_session_id(
        &mode,
        &files,
        session_id.as_deref(),
        remote_workspace_given,
        socket.as_ref(),
        config.as_deref(),
    )?;
    if socket.is_some() || matches!(mode, Mode::Grammar(_)) {
        bail!("SSH sessions select their remote endpoint by workspace or --session");
    }
    let remote = remote_options(ssh_options.target(ssh_host))?;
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
    match mode {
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
            let target = management_id.map_or(StopTarget::Workspace(workspace), |id| {
                StopTarget::Session(id.to_owned())
            });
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
            let selection = session_id.map_or_else(
                || remote::RemoteSelection::Workspace {
                    workspace,
                    config,
                    attach_only: mode == Mode::Attach,
                },
                remote::RemoteSelection::Session,
            );
            connect_remote(remote, selection, &files)
        }
        Mode::Manager | Mode::Grammar(_) => unreachable!(),
    }
}

fn run_grammar(action: &GrammarAction, files: &[PathBuf]) -> Result<()> {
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
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "The local entry point shares workspace and target resolution across management modes, then uses the resolved session to prepare the editor connection."
)]
fn run_editor(mut args: EditorArgs, startup: &mut Startup) -> Result<()> {
    if let Some(ssh_host) = args.ssh_host.take() {
        return run_remote_editor(args, ssh_host);
    }
    let EditorArgs {
        mode,
        workspace,
        socket,
        config,
        mut files,
        force,
        json,
        session_id,
        session_name,
        session_lifetime,
        ssh_options,
        remote_workspace,
        ..
    } = args;

    let workspace_given = workspace.is_some();
    let management_id = management_session_id(
        &mode,
        &files,
        session_id.as_deref(),
        workspace_given || remote_workspace.is_some(),
        socket.as_ref(),
        config.as_deref(),
    )?;
    if !ssh_options.is_empty() || remote_workspace.is_some() {
        bail!("SSH connection options require --ssh HOST");
    }
    if let Mode::Grammar(action) = mode {
        if workspace_given || socket.is_some() || config.is_some() {
            bail!("usage: zess --grammar fetch|build [GRAMMARS...]");
        }
        return run_grammar(&action, &files);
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
            "Restart restores documents and layout when supported; undo history is lost{}.",
            if force {
                "; unsaved changes will be discarded"
            } else {
                ""
            }
        );
        let session = manager.restart_target(
            &target,
            workspace.as_deref(),
            local_config(config, &Mode::Restart)?.as_deref(),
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
        files[0].clone_from(&workspace);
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
    let config = local_config(config, &mode)?;
    if mode == Mode::Server {
        return serve_editor(
            workspace,
            &socket,
            &files,
            config,
            session_name,
            session_lifetime,
            startup,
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

    let entry = restart::Entry {
        workspace: workspace.clone(),
        config,
        return_to: restart::ReturnTo::Shell,
    };
    let launcher = session_manager::Launcher::local(manager.clone(), entry.clone());
    let target = local_editor_target(
        &manager,
        &mode,
        &workspace,
        socket,
        socket_given,
        selected_session,
    )?;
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
    zess_terminal::run_with_session_menu(
        Box::new(SessionConnectionFactory {
            manager,
            target,
            entry,
        }),
        &files,
        &launcher,
    )
}

fn local_config(config: Option<PathBuf>, mode: &Mode) -> Result<Option<PathBuf>> {
    let Some(path) = config else {
        return Ok(default_config(&NativeFileSystem, &NativePlatform));
    };
    let path = NativePlatform.absolute_path(&path)?;
    if matches!(mode, Mode::Edit | Mode::Attach | Mode::Manager) {
        HelixSyntaxProvider::initialize_shared(&path)?;
    }
    Ok(Some(path))
}

fn default_config(filesystem: &dyn FileSystem, host: &dyn Platform) -> Option<PathBuf> {
    host.user_dirs()
        .ok()?
        .zess_init_files()
        .into_iter()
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

fn run_args(initial: Vec<String>, startup: &mut Startup) -> Result<()> {
    match cli::parse(initial)? {
        Command::Clipboard(operation) => zess_terminal::run_clipboard_helper(&operation),
        Command::Proxy(mode) => {
            let manager = server::SessionManager::native();
            match mode {
                zess_remote::ProxyMode::Single => {
                    remote::serve_proxy(&manager, &NativeFileSystem, &NativePlatform)
                }
                zess_remote::ProxyMode::Multiplexed => {
                    let filesystem: Arc<dyn FileSystem> = Arc::new(NativeFileSystem);
                    let host: Arc<dyn Platform> = Arc::new(NativePlatform);
                    remote::serve_mux(&manager, &filesystem, &host)
                }
            }
        }
        Command::Ssh(SshCommand {
            target,
            selection,
            files,
        }) => connect_remote(remote_options(target)?, selection, &files),
        Command::SessionCall {
            session_id,
            target,
            json,
            stdin,
            namespace,
            args,
        } => {
            let stream = match target {
                Some(target) => remote_options(target)?.open_plugin(session_id)?,
                None => server::SessionManager::native().open_plugin(session_id)?,
            };
            let command = zess_protocol::plugin::Command {
                namespace,
                args,
                stdin,
                json,
            };
            match zess_protocol::plugin::call(
                stream,
                &command,
                std::io::stdin().lock(),
                std::io::stdout().lock(),
                std::io::stderr().lock(),
            )? {
                zess_protocol::plugin::Outcome::Completed => Ok(()),
                zess_protocol::plugin::Outcome::Rejected => std::process::exit(1),
            }
        }
        Command::Help => {
            println!(
                "Zess — terminal editor with Wisp plugins\n\nUsage: zess [OPTIONS] [FILES...]\n       {SSH_USAGE}\n       zess ssh://[USER@]HOST[:PORT]/WORKSPACE\n       zess session manager [--workspace DIR] [--config FILE]\n       zess session new [NAME] [OPTIONS]\n       zess session list [OPTIONS]\n       zess session call --session ID [--ssh HOST] [--json] [--stdin] NAMESPACE [ARGS...]\n       zess session attach [NAME|ID] [OPTIONS]\n       zess session stop [NAME|ID] [OPTIONS]\n       zess session restart [NAME|ID] [OPTIONS]\n\nOptions: --workspace DIR, --config FILE, --ssh HOST, --json\nSession calls require session_id from session list --json. --stdin forwards UTF-8 input. Input and output stream in 32 KiB chunks.\nSee zess ssh --help for SSH connection options.\nCtrl-z detaches. :q exits from the last editor pane if all buffers are saved.\nRestart restores documents and layout when supported; undo history is lost. --force discards unsaved changes.\nRelease clients deploy matching SSH servers. Development clients use a compatible Zess installed on the SSH host."
            );
            Ok(())
        }
        Command::SshHelp => {
            println!(
                "Usage: {SSH_USAGE}\n\nOptions: --ssh-port PORT, --ssh-user USER, --ssh-identity FILE, --ssh-config FILE, --ssh-jump HOST, --config FILE\nDIR defaults to . on the SSH host. --config applies when creating a session in DIR.\n--new creates and attaches to a named session and fails if the name is already in use."
            );
            Ok(())
        }
        Command::Version => {
            println!("zess {}", zess_build::version());
            Ok(())
        }
        Command::SessionManager { workspace, config } => {
            let workspace = match workspace {
                Some(path) => path,
                None => NativePlatform.current_dir()?,
            };
            let config = local_config(config, &Mode::Manager)?;
            let entry = restart::Entry {
                workspace,
                config,
                return_to: restart::ReturnTo::SessionManager,
            };
            let launcher =
                session_manager::Launcher::local(server::SessionManager::native(), entry);
            session_manager::run(&launcher, None)
        }
        Command::Editor(args) => run_editor(args, startup),
    }
}

fn run_git_editor(path: &Path) -> Result<()> {
    let expected = std::env::var_os("ZESS_GIT_MESSAGE_PATH").context("missing Git message path")?;
    anyhow::ensure!(
        path.canonicalize()? == Path::new(&expected).canonicalize()?,
        "Git requested an unexpected editor file"
    );
    let endpoint =
        std::env::var_os("ZESS_GIT_EDITOR_ENDPOINT").context("missing Git editor endpoint")?;
    let mut stream = NativeLocalIpc.connect(&SocketPath::private(endpoint.into()))?;
    let mut response = [0];
    stream
        .read_exact(&mut response)
        .context("Git editor disconnected")?;
    anyhow::ensure!(response == [1], "Git commit cancelled");
    Ok(())
}

pub fn run() -> Result<()> {
    anyhow::ensure!(
        cfg!(any(target_os = "linux", windows)),
        "Zess supports Linux and Windows"
    );
    // Capture the installation path before the client or an SSH proxy can outlive an upgrade.
    let _ = NativePlatform.installed_executable();
    let mut args = std::env::args_os().skip(1);
    let first = args.next();
    if first.as_deref() == Some(std::ffi::OsStr::new("--git-editor")) {
        let path = args.next().context("missing Git message path")?;
        return run_git_editor(Path::new(&path));
    }
    if std::env::var_os("ZESS_SSH_ASKPASS_ENDPOINT").is_none()
        && first.as_deref().is_some_and(remote::transport::is_command)
    {
        return remote::transport::serve(args);
    }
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
    if initial.first().is_some_and(|arg| arg == restart::COMMAND) {
        let [_, request, plan] = initial.as_slice() else {
            bail!("expected the terminal restart request and the server plan");
        };
        return restart::resume(request, plan);
    }
    let mut startup = Startup::default();
    if initial.first().is_some_and(|arg| arg == "server")
        && initial.get(1).is_some_and(|arg| arg == STARTUP_NOTIFY_ARG)
    {
        initial.remove(1);
        startup.pipe = Some(take_startup_pipe().context("open daemon startup pipe")?);
        if initial.get(1).is_some_and(|arg| arg == server::RESTORE_ARG) {
            anyhow::ensure!(initial.len() >= 3, "missing session handoff path");
            initial.remove(1);
            startup.restore = Some(initial.remove(1).into());
        }
    }
    let result = run_args(initial, &mut startup);
    if let Err(error) = &result
        && let Some(mut startup) = startup.pipe
    {
        let _ = framing::write(
            &mut startup,
            &DaemonStartup::Err(ErrorReport::capture(error)),
        );
    }
    result
}
