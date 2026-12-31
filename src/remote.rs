use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::Shutdown,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use zess_error::ErrorReport;
use zess_ipc::{
    LocalIpc, NativeLocalIpc, ReadEvents, SocketPath, Stream, WakeSignal, platform::ProcessWait,
};
use zess_platform::{Cancellation, FileSystem, Platform};
use zess_protocol::{
    ClientMessage, ConnectionError, PROTOCOL_VERSION, Retriable, ServerMessage, SessionId,
    VersionInfo,
};
use zess_remote::{
    AskpassBroker, ProgressReporter, ProxyFailureRetry, ProxyHandshake, ProxyOperation,
    ProxyRequest, RemoteProgress, RemoteStage, SessionOpening, SessionReplacementDecision,
    SshPrompt, SshPromptHandler, SshPromptKind, SshTarget, StopTarget, handshake_proxy,
};
use zess_terminal::{
    AuthenticationKind, AuthenticationPrompt, ByteProgress, ConnectionContext, ConnectionFactory,
    ConnectionProgress, ConnectionStream, SessionCandidate,
};

use crate::server::{SessionInfo, SessionManager, SessionTarget};

#[cfg(test)]
mod tests;
pub(crate) mod transport;

#[derive(Clone)]
pub struct RemoteOptions {
    pub target: SshTarget,
    pub bootstrap: Arc<dyn zess_remote::ServerBootstrap>,
}

pub struct SshAddress<'a> {
    pub host: &'a str,
    pub user: Option<&'a str>,
    pub port: Option<u16>,
    pub workspace: &'a str,
}

impl<'a> SshAddress<'a> {
    pub fn parse(address: &'a str) -> Result<Self> {
        let address = address
            .strip_prefix("ssh://")
            .context("invalid SSH address")?;
        let authority = address
            .split_once('/')
            .map(|(authority, _)| authority)
            .context("SSH address needs an absolute workspace path")?;
        let workspace = &address[authority.len()..];
        let (user, authority) = if let Some((user, host)) = authority.split_once('@') {
            if user.is_empty() || user.contains([':', '@']) {
                bail!("SSH address user must not contain a password");
            }
            (Some(user), host)
        } else {
            (None, authority)
        };
        let (host, port) = if let Some(host) = authority.strip_prefix('[') {
            let (host, suffix) = host.split_once(']').context("invalid SSH IPv6 address")?;
            host.parse::<std::net::Ipv6Addr>()
                .context("invalid SSH IPv6 address")?;
            let port = if suffix.is_empty() {
                None
            } else {
                Some(suffix.strip_prefix(':').context("invalid SSH address")?)
            };
            (host, port)
        } else if let Some((host, port)) = authority.split_once(':') {
            if port.contains(':') {
                bail!("IPv6 SSH addresses must be enclosed in brackets");
            }
            (host, Some(port))
        } else {
            (authority, None)
        };
        if host.is_empty() || host.contains('@') {
            bail!("SSH address needs a host");
        }
        let port = port
            .filter(|port| !port.is_empty())
            .map(|port| port.parse().context("invalid SSH port"))
            .transpose()?;
        Ok(Self {
            host,
            user,
            port,
            workspace,
        })
    }
}

pub enum RemoteSelection {
    Workspace {
        workspace: String,
        config: Option<String>,
        attach_only: bool,
    },
    NewSession {
        name: String,
        workspace: String,
        config: Option<String>,
    },
    Session(String),
    Resume {
        id: SessionId,
        config: Option<String>,
    },
    Recreate {
        name: Option<String>,
        workspace: String,
        config: Option<String>,
    },
}

impl RemoteSelection {
    pub(super) fn config(&self) -> Option<&str> {
        match self {
            Self::Session(_) => None,
            Self::Workspace { config, .. }
            | Self::NewSession { config, .. }
            | Self::Recreate { config, .. }
            | Self::Resume { config, .. } => config.as_deref(),
        }
    }
}

pub struct RemoteConnectionFactory {
    entry: crate::restart::Entry,
    options: RemoteOptions,
    selection: RemoteSelection,
    selected_session: Option<SessionInfo>,
    session_id: Option<SessionId>,
    ipc: Arc<dyn LocalIpc>,
    program: PathBuf,
    display: String,
    menu_source: String,
}

impl RemoteConnectionFactory {
    fn select_initial_workspace_session(
        &mut self,
        options: &RemoteOptions,
        context: &ConnectionContext,
    ) -> Result<(), ConnectionError> {
        if context.session_id().is_none()
            && self.session_id.is_none()
            && self.selected_session.is_none()
            && let RemoteSelection::Workspace {
                workspace,
                attach_only,
                ..
            } = &self.selection
        {
            let sessions = options.workspace_sessions(workspace.clone())?;
            let selected = match sessions.as_slice() {
                [] if *attach_only => {
                    return Err(ConnectionError::non_retryable(anyhow!(
                        "no session exists for the remote workspace"
                    )));
                }
                [] => None,
                [session] => Some(session),
                _ => {
                    let candidates = sessions
                        .iter()
                        .map(|session| SessionCandidate {
                            id: session.session_id.clone(),
                            display: session.name.clone().unwrap_or_else(|| session.id.clone()),
                            workspace: session.workspace.clone(),
                        })
                        .collect();
                    let id = context
                        .choose_session(candidates)
                        .map_err(ConnectionError::retryable)?
                        .context("session selection cancelled")
                        .map_err(ConnectionError::non_retryable)?;
                    Some(
                        sessions
                            .iter()
                            .find(|session| session.session_id == id)
                            .context("selected session is no longer available")
                            .map_err(ConnectionError::non_retryable)?,
                    )
                }
            };
            self.selected_session = selected.cloned();
        }
        Ok(())
    }

    fn proxy_operation(&self, pinned_session: Option<&SessionId>) -> ProxyOperation {
        match (pinned_session, &self.selection) {
            (Some(id), _) | (None, RemoteSelection::Resume { id, .. }) => {
                ProxyOperation::AttachSession {
                    session_id: id.0.clone(),
                    opening: None,
                }
            }
            (
                None,
                RemoteSelection::Recreate {
                    name,
                    workspace,
                    config,
                },
            ) => ProxyOperation::RecreateAndAttach {
                name: name.clone(),
                workspace: workspace.clone(),
                config: config.clone(),
            },
            (None, RemoteSelection::Session(selector)) => ProxyOperation::AttachSession {
                session_id: selector.clone(),
                opening: Some(SessionOpening::BySelector),
            },
            (
                None,
                RemoteSelection::NewSession {
                    name,
                    workspace,
                    config,
                },
            ) => ProxyOperation::CreateAndAttach {
                name: name.clone(),
                workspace: workspace.clone(),
                config: config.clone(),
            },
            (
                None,
                RemoteSelection::Workspace {
                    workspace, config, ..
                },
            ) => self.selected_session.as_ref().map_or_else(
                || ProxyOperation::Attach {
                    workspace: workspace.clone(),
                    files: Vec::new(),
                    config: config.clone(),
                },
                |selected| ProxyOperation::AttachSession {
                    session_id: selected.session_id.0.clone(),
                    opening: Some(SessionOpening::Selected {
                        endpoint: selected.endpoint.clone(),
                        config: config.clone(),
                    }),
                },
            ),
        }
    }
}

struct ConnectionObserver(ConnectionContext);

impl ProgressReporter for ConnectionObserver {
    fn report(&self, event: RemoteProgress) {
        let (stage, bytes) = match event {
            RemoteProgress::Stage(stage) => (stage, None),
            RemoteProgress::Transfer {
                stage,
                completed,
                total,
            } => (stage, Some(ByteProgress { completed, total })),
            RemoteProgress::Diagnostic(message) => {
                self.0.progress(ConnectionProgress {
                    message,
                    bytes: None,
                });
                return;
            }
        };
        let message = match stage {
            RemoteStage::DetectingPlatform => "Detecting remote platform…",
            RemoteStage::CheckingInstalledServer => {
                "Looking for installed Zess on the remote host…"
            }
            RemoteStage::CheckingCache => "Checking for a matching server…",
            RemoteStage::Downloading => "Downloading matching server…",
            RemoteStage::Uploading => "Uploading server…",
            RemoteStage::Installing => "Installing server…",
            RemoteStage::Connecting => "Connecting to remote server…",
            RemoteStage::Ready => "Attaching to session…",
        };
        self.0.progress(ConnectionProgress {
            message: message.into(),
            bytes,
        });
    }
}

impl SshPromptHandler for ConnectionObserver {
    fn authenticate(
        &self,
        prompt: SshPrompt,
        cancellation: &dyn Cancellation,
    ) -> Result<Option<String>> {
        let kind = match prompt.kind {
            SshPromptKind::Secret => AuthenticationKind::Secret,
            SshPromptKind::Visible => AuthenticationKind::Visible,
            SshPromptKind::Confirmation => AuthenticationKind::Confirmation,
            SshPromptKind::Information => AuthenticationKind::Information,
        };
        self.0.authenticate_with_cancellation(
            AuthenticationPrompt {
                message: prompt.message,
                kind,
            },
            cancellation,
        )
    }
}

struct RemoteStream {
    connection: Stream,
    transport: transport::TransportProcess,
    input: Option<ReadEvents>,
    session_id: SessionId,
    attach_notice: Option<String>,
    history_options: RemoteOptions,
}

impl Read for RemoteStream {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        match &mut self.input {
            Some(input) => input.read(bytes),
            None => self.connection.read(bytes),
        }
    }
}

impl Write for RemoteStream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.connection.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.connection.flush()
    }
}

impl ConnectionStream for RemoteStream {
    fn session_id(&self) -> Option<&SessionId> {
        Some(&self.session_id)
    }

    fn attached(&mut self) {
        let options = self.history_options.clone();
        let existing = self.transport.existing();
        let _ = std::thread::Builder::new()
            .name("zess-ssh-session-history".into())
            .spawn(move || {
                let _ = options.sessions_on(existing);
            });
    }

    fn take_attach_notice(&mut self) -> Option<String> {
        self.attach_notice.take()
    }

    fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.connection.set_nonblocking(nonblocking)
    }

    fn wake_on_activity(&mut self, wake: Arc<WakeSignal>) -> io::Result<()> {
        self.input = Some(ReadEvents::new(&self.connection, wake)?);
        Ok(())
    }

    fn wait_for_server_exit(&mut self, timeout: Duration) -> Result<bool> {
        let deadline = Instant::now() + timeout;
        // The remote bridge waits for the session process before forwarding its final message.
        (|| -> Result<()> {
            self.connection.set_nonblocking(true)?;
            loop {
                match self.read(&mut [0; 1024]) {
                    Ok(0) => return self.transport.close_if_idle(deadline),
                    Ok(_) => {}
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) => {}
                    Err(error) => return Err(error.into()),
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                anyhow::ensure!(
                    !remaining.is_zero(),
                    "local SSH transport did not release the session channel before the deadline"
                );
                std::thread::sleep(Duration::from_millis(10).min(remaining));
            }
        })()
        .context("remote session exited, but local SSH transport cleanup failed")?;
        Ok(true)
    }
}

impl ConnectionFactory for RemoteConnectionFactory {
    fn prepare_restart(
        &self,
        session: &SessionId,
        client_id: &str,
    ) -> Result<zess_terminal::RestartLauncher> {
        crate::restart::Route::Remote {
            route: crate::session_manager::RemoteRoute::from(&self.options.target),
            config: self.selection.config().map(str::to_owned),
        }
        .prepare(&self.entry, session, client_id)
    }

    fn display_target(&'_ self) -> &'_ str {
        &self.display
    }

    fn is_remote(&self) -> bool {
        true
    }

    fn session_menu_source(&self) -> Option<&str> {
        Some(&self.menu_source)
    }

    fn connect(
        &mut self,
        context: &ConnectionContext,
    ) -> Result<Box<dyn ConnectionStream>, ConnectionError> {
        context
            .cancellation()
            .check()
            .map_err(ConnectionError::non_retryable)?;
        let (options, _broker) = self.options.with_connection_context(
            self.ipc.as_ref(),
            self.program.clone(),
            context,
        )?;
        self.select_initial_workspace_session(&options, context)?;
        let pinned_session = context.session_id().or(self.session_id.as_ref());
        let operation = self.proxy_operation(pinned_session);
        let mut request = ProxyRequest::new(operation);
        let replacement_confirmation = matches!(
            &request.operation,
            ProxyOperation::Attach { .. }
                | ProxyOperation::AttachSession {
                    opening: Some(_),
                    ..
                }
        );
        request.replacement_confirmation = replacement_confirmation;
        let transport::Channel {
            stream: mut connection,
            transport,
        } = transport::open(&options, self.ipc.clone(), &self.program)?;
        let ready = handshake_proxy(&mut connection, &options.target, &request, |session| {
            if !replacement_confirmation
                || self
                    .selected_session
                    .as_ref()
                    .is_some_and(|selected| selected.session_id != session.session_id)
            {
                return Err(ConnectionError::non_retryable(anyhow!(
                    "Unexpected session restart confirmation from the remote proxy"
                )));
            }
            crate::confirm_replacement("remote", context, session)
        })?;
        let id = SessionId(
            ready
                .session_id
                .context("remote proxy did not identify the session")
                .map_err(ConnectionError::non_retryable)?,
        );
        let replaced_protocol = ready.replaced_protocol;
        let expected_session = pinned_session.or_else(|| {
            if let RemoteSelection::Resume { id, .. } = &self.selection {
                return Some(id);
            }
            self.selected_session
                .as_ref()
                .filter(|_| replaced_protocol.is_none())
                .map(|selected| &selected.session_id)
        });
        if expected_session.is_some_and(|expected| id != *expected) {
            return Err(ConnectionError::non_retryable(anyhow!(
                "the original zess session is no longer available"
            )));
        }
        context
            .cancellation()
            .check()
            .map_err(ConnectionError::non_retryable)?;
        if !matches!(
            self.selection,
            RemoteSelection::NewSession { .. } | RemoteSelection::Recreate { .. }
        ) {
            self.session_id = Some(id.clone());
        }
        Ok(Box::new(RemoteStream {
            connection,
            transport,
            input: None,
            session_id: id,
            history_options: self.options.clone(),
            attach_notice: replaced_protocol.map(|previous| {
                format!("Remote session restarted for protocol {PROTOCOL_VERSION} (previously {previous})")
            }),
        }))
    }
}

impl RemoteOptions {
    pub(crate) fn with_connection_context(
        &self,
        ipc: &dyn LocalIpc,
        program: PathBuf,
        context: &ConnectionContext,
    ) -> Result<(Self, AskpassBroker), ConnectionError> {
        let observer = Arc::new(ConnectionObserver(context.clone()));
        let broker = AskpassBroker::start(
            ipc,
            program,
            context.cancellation().clone(),
            observer.clone(),
        )
        .map_err(ConnectionError::retryable)?;
        let mut options = self.clone();
        options.target.cancellation = Some(context.cancellation().clone());
        options.target.progress = Some(observer);
        options.target.askpass = Some(broker.config().clone());
        Ok((options, broker))
    }

    pub fn connection_factory(
        self,
        selection: RemoteSelection,
        ipc: Arc<dyn LocalIpc>,
        program: PathBuf,
        entry: crate::restart::Entry,
    ) -> RemoteConnectionFactory {
        let display = match &selection {
            RemoteSelection::Workspace { workspace, .. }
            | RemoteSelection::Recreate { workspace, .. } => {
                format!("{}:{workspace}", self.target.host)
            }
            RemoteSelection::Resume { id, .. } => {
                format!("{} (session {})", self.target.host, id.0)
            }
            RemoteSelection::Session(id) => format!("{} (session {id})", self.target.host),
            RemoteSelection::NewSession {
                name, workspace, ..
            } => format!("{}:{workspace} (new session {name})", self.target.host),
        };
        let menu_source = crate::session_manager::remote_source(&self.target);
        RemoteConnectionFactory {
            entry,
            options: self,
            selection,
            ipc,
            program,
            display,
            menu_source,
            selected_session: None,
            session_id: None,
        }
    }

    pub(crate) fn selected_connection_factory(
        self,
        session: &SessionInfo,
        config: Option<String>,
        ipc: Arc<dyn LocalIpc>,
        program: PathBuf,
        entry: crate::restart::Entry,
    ) -> RemoteConnectionFactory {
        let mut factory = self.connection_factory(
            RemoteSelection::Workspace {
                workspace: session.workspace.clone(),
                config,
                attach_only: true,
            },
            ipc,
            program,
            entry,
        );
        factory.selected_session = Some(session.clone());
        factory
    }

    fn open_operation(
        &self,
        mut connection: Stream,
        operation: ProxyOperation,
    ) -> Result<Stream, ConnectionError> {
        handshake_proxy(
            &mut connection,
            &self.target,
            &ProxyRequest::new(operation),
            |_| Ok(false),
        )?;
        Ok(connection)
    }

    fn request_on(
        &self,
        connection: Stream,
        operation: ProxyOperation,
    ) -> Result<ProxyResponse, ConnectionError> {
        let mut connection = self.open_operation(connection, operation)?;
        let response = transport::read_response(&mut connection, &self.target)?;
        match response {
            ProxyResponse::Failed { error } => Err(ConnectionError::retryable(error)),
            response => Ok(response),
        }
    }

    fn request(&self, operation: ProxyOperation) -> Result<ProxyResponse, ConnectionError> {
        let program = std::env::current_exe().map_err(ConnectionError::non_retryable)?;
        let connection = transport::open(self, Arc::new(NativeLocalIpc), &program)?.stream;
        self.request_on(connection, operation)
    }

    fn remember_session_list(&self, response: ProxyResponse) -> Result<Vec<SessionInfo>> {
        match response {
            ProxyResponse::Sessions { sessions } => {
                crate::session_manager::remember_remote(&self.target, sessions.clone());
                Ok(sessions)
            }
            _ => bail!("remote manager did not return a session list"),
        }
    }

    fn sessions_on(&self, existing: transport::ExistingTransport) -> Result<Vec<SessionInfo>> {
        let mut options = self.clone();
        options.target.request_deadline = Some(Instant::now() + Duration::from_secs(2));
        let connection = existing.open(&options.target)?;
        let response = options.request_on(connection, ProxyOperation::List)?;
        options.remember_session_list(response)
    }

    pub(crate) fn existing_sessions(
        &self,
        ipc: Arc<dyn LocalIpc>,
        program: &Path,
    ) -> Result<Vec<SessionInfo>> {
        self.sessions_on(transport::ExistingTransport::for_target(
            &self.target,
            ipc,
            program,
        )?)
    }

    pub(crate) fn stop_instance(&self, session: &SessionInfo) -> Result<()> {
        match self.request(ProxyOperation::StopInstance {
            endpoint: session.endpoint.clone(),
            session_id: session.session_id.clone(),
        })? {
            ProxyResponse::Stopped => Ok(()),
            _ => bail!("remote manager did not confirm the stopped session"),
        }
    }

    pub(crate) fn restart_instance(
        &self,
        session: &SessionInfo,
        config: Option<String>,
    ) -> Result<SessionInfo> {
        match self.request(ProxyOperation::RestartInstance {
            endpoint: session.endpoint.clone(),
            session_id: session.session_id.clone(),
            config,
        })? {
            ProxyResponse::Session { session } => Ok(session),
            _ => bail!("remote manager did not return the restarted session"),
        }
    }

    pub(crate) fn open_plugin(&self, session_id: SessionId) -> Result<Stream> {
        let program = std::env::current_exe()?;
        let stream = transport::open(self, Arc::new(NativeLocalIpc), &program)?.stream;
        Ok(self.open_operation(stream, ProxyOperation::PluginCall { session_id })?)
    }

    pub fn sessions(&self) -> Result<Vec<SessionInfo>> {
        let response = self.request(ProxyOperation::List)?;
        self.remember_session_list(response)
    }

    fn workspace_sessions(&self, workspace: String) -> Result<Vec<SessionInfo>, ConnectionError> {
        match self.request(ProxyOperation::WorkspaceSessions { workspace })? {
            ProxyResponse::Sessions { sessions } => Ok(sessions),
            _ => Err(ConnectionError::non_retryable(anyhow!(
                "remote manager did not return workspace sessions"
            ))),
        }
    }

    pub fn create(
        &self,
        workspace: String,
        config: Option<String>,
        files: Vec<String>,
        name: Option<String>,
    ) -> Result<SessionInfo> {
        match self.request(ProxyOperation::Start {
            workspace,
            config,
            files,
            name,
        })? {
            ProxyResponse::Session { session } => Ok(session),
            _ => bail!("remote manager did not return the created session"),
        }
    }

    pub fn stop(&self, target: StopTarget, force: bool) -> Result<()> {
        match self.request(ProxyOperation::Stop { target, force })? {
            ProxyResponse::Stopped => Ok(()),
            _ => bail!("remote manager did not confirm the stopped session"),
        }
    }

    pub fn restart(
        &self,
        session_id: Option<String>,
        workspace: Option<String>,
        config: Option<String>,
        force: bool,
    ) -> Result<SessionInfo> {
        match self.request(ProxyOperation::Restart {
            session_id,
            workspace,
            config,
            force,
        })? {
            ProxyResponse::Session { session } => Ok(session),
            _ => bail!("remote manager did not return the restarted session"),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ProxyResponse {
    Sessions {
        sessions: Vec<SessionInfo>,
    },
    Session {
        session: SessionInfo,
    },
    Stopped,
    Failed {
        #[serde(flatten)]
        error: ErrorReport,
    },
}

fn workspace_path(
    workspace: &str,
    filesystem: &dyn FileSystem,
    host: &dyn Platform,
) -> Result<PathBuf, ConnectionError> {
    let path = if workspace == "~" {
        host.user_dirs().map_err(ConnectionError::retryable)?.home
    } else if let Some(relative) = workspace.strip_prefix("~/") {
        host.user_dirs()
            .map_err(ConnectionError::retryable)?
            .home
            .join(relative)
    } else {
        PathBuf::from(workspace)
    };
    let path = if path.is_absolute() {
        path
    } else {
        host.current_dir()
            .map_err(ConnectionError::retryable)?
            .join(path)
    };
    filesystem.canonicalize(&path).map_err(|error| {
        let failure = if matches!(
            error.kind(),
            io::ErrorKind::NotFound
                | io::ErrorKind::NotADirectory
                | io::ErrorKind::PermissionDenied
        ) {
            ConnectionError::non_retryable(error)
        } else {
            ConnectionError::retryable(error)
        };
        failure.context(format!("open remote workspace {}", path.display()))
    })
}

fn prompt_for_replacement(
    input: &mut impl BufRead,
    output: &mut impl Write,
    info: &SessionInfo,
) -> Result<bool, ConnectionError> {
    zess_remote::write_request(
        output,
        &ProxyHandshake::ConfirmReplacement {
            session: info.into(),
        },
    )
    .map_err(ConnectionError::non_retryable)?;
    match zess_remote::read_request(input).map_err(ConnectionError::non_retryable)? {
        SessionReplacementDecision::Replace { session_id } if session_id == info.session_id => {
            Ok(true)
        }
        SessionReplacementDecision::Cancel => Ok(false),
        SessionReplacementDecision::Replace { .. } => Err(ConnectionError::non_retryable(anyhow!(
            "Restart confirmation identified a different session"
        ))),
    }
}

fn serve_proxy_stream(
    input: impl Read + Send + 'static,
    mut writer: impl Write,
    manager: &SessionManager,
    filesystem: &dyn FileSystem,
    host: &dyn Platform,
) -> Result<()> {
    let mut input = BufReader::new(input);
    let hello: ClientMessage = zess_remote::read_request(&mut input)?;
    let ClientMessage::Hello { version: peer } = hello else {
        bail!("remote proxy expected hello");
    };
    let version = VersionInfo::new(zess_build::version());
    zess_remote::write_request(
        &mut writer,
        &ServerMessage::Hello {
            version: version.clone(),
        },
    )?;
    version.check_compatible(&peer)?;
    let prepared = zess_remote::read_request::<ProxyRequest>(&mut input)
        .map_err(ConnectionError::retryable)
        .and_then(|request| {
            let replacement_confirmation = request.replacement_confirmation;
            prepare_proxy(request, manager, filesystem, host, |info| {
                if !replacement_confirmation {
                    let label = info.name.as_deref().unwrap_or(&info.id);
                    let protocol = info.version.protocol_version;
                    let reason = if info.modified {
                        "has unsaved changes. Save them with a matching client, detach, and retry"
                    } else if info.attached {
                        "has an attached terminal. Detach it and retry"
                    } else {
                        "did not shut down automatically. Stop it on the remote host or retry with restart confirmation"
                    };
                    return Err(ConnectionError::non_retryable(anyhow!(
                        "Session {label} uses protocol {protocol} and {reason}"
                    )));
                }
                prompt_for_replacement(&mut input, &mut writer, info)
            })
        });
    let output = match prepared {
        Ok(output) => output,
        Err(error) => {
            let retry = if error.is_retriable() {
                ProxyFailureRetry::Allowed
            } else {
                ProxyFailureRetry::RequiresIntervention
            };
            return zess_remote::write_request(
                &mut writer,
                &ProxyHandshake::Failed {
                    error: ErrorReport::from_error(&error),
                    retry,
                },
            );
        }
    };
    let ready = match &output {
        ProxyOutput::Stream {
            session_id,
            replaced_protocol,
            ..
        } => ProxyHandshake::Ready {
            session_id: Some(session_id.clone()),
            replaced_protocol: *replaced_protocol,
        },
        ProxyOutput::Plugin(_) | ProxyOutput::Response(_) => ProxyHandshake::Ready {
            session_id: None,
            replaced_protocol: None,
        },
    };
    zess_remote::write_request(&mut writer, &ready)?;
    match output {
        ProxyOutput::Stream {
            stream,
            endpoint,
            peer,
            ..
        } => bridge(input, writer, stream, peer.as_ref(), |id| {
            manager.wait_for_replacement(&SocketPath::from(PathBuf::from(&endpoint)), id)?;
            Ok(())
        }),
        ProxyOutput::Plugin(session) => zess_protocol::plugin::relay(input, writer, session),
        ProxyOutput::Response(response) => zess_remote::write_request(&mut writer, &response),
    }
}

pub fn serve_proxy(
    manager: &SessionManager,
    filesystem: &dyn FileSystem,
    host: &dyn Platform,
) -> Result<()> {
    serve_proxy_stream(io::stdin(), io::stdout(), manager, filesystem, host)
}

pub fn serve_mux(
    manager: &SessionManager,
    filesystem: &Arc<dyn FileSystem>,
    host: &Arc<dyn Platform>,
) -> Result<()> {
    let mux = zess_remote::open_server_mux(io::stdin(), io::stdout())?;
    while let Some(stream) = mux.accept()? {
        let manager = manager.clone();
        let filesystem = filesystem.clone();
        let host = host.clone();
        std::thread::Builder::new()
            .name("zess-remote-proxy".into())
            .spawn(move || {
                let (input, writer) = stream.split();
                if let Err(error) =
                    serve_proxy_stream(input, writer, &manager, filesystem.as_ref(), host.as_ref())
                {
                    eprintln!("Remote proxy stream: {error:#}");
                }
            })?;
    }
    Ok(())
}

enum ProxyOutput {
    Plugin(Stream),
    Stream {
        stream: Stream,
        session_id: String,
        endpoint: String,
        peer: Box<dyn ProcessWait>,
        replaced_protocol: Option<u32>,
    },
    Response(ProxyResponse),
}

fn proxy_config(
    config: Option<String>,
    filesystem: &dyn FileSystem,
    host: &dyn Platform,
) -> Option<PathBuf> {
    config
        .map(PathBuf::from)
        .or_else(|| crate::default_config(filesystem, host))
}

fn attach_proxy_session(
    selector: &str,
    opening: Option<SessionOpening>,
    manager: &SessionManager,
    filesystem: &dyn FileSystem,
    host: &dyn Platform,
    confirm: impl FnOnce(&SessionInfo) -> Result<bool, ConnectionError>,
) -> Result<ProxyOutput, ConnectionError> {
    if let Some(opening) = opening {
        let (target, config) = match opening {
            SessionOpening::BySelector => (manager.resolve(selector)?, None),
            SessionOpening::Selected { endpoint, config } => (
                manager.session_at(Path::new(&endpoint), SessionId(selector.to_owned()))?,
                config,
            ),
        };
        let config = proxy_config(config, filesystem, host);
        let connection = manager
            .connect_or_replace_selected(&target, config.as_deref(), confirm)
            .map_err(|error| error.context(format!("connect remote session {selector}")))?;
        return Ok(ProxyOutput::Stream {
            stream: connection.stream,
            session_id: connection.info.session_id.0,
            endpoint: connection.info.endpoint,
            peer: connection.process,
            replaced_protocol: connection.replaced_protocol,
        });
    }
    let target = manager.resolve(selector)?;
    let (stream, info, peer): (_, _, Box<dyn ProcessWait>) = match &target {
        SessionTarget::Instance { .. } => {
            let (stream, info, peer) = manager
                .connect_selected(&target)
                .map_err(|error| error.context(format!("connect remote session {selector}")))?;
            (stream, info, peer)
        }
        SessionTarget::Endpoint(endpoint) => {
            let info = manager
                .inspect(endpoint)
                .with_context(|| format!("inspect remote session {selector}"))
                .map_err(ConnectionError::retryable)?;
            let stream = manager
                .connect(endpoint)
                .with_context(|| format!("connect remote session {selector}"))
                .map_err(ConnectionError::retryable)?;
            let peer = manager.watch(&stream).map_err(ConnectionError::retryable)?;
            (stream, info, peer)
        }
    };
    manager.check_protocol(&info.version)?;
    Ok(ProxyOutput::Stream {
        stream,
        session_id: info.session_id.0,
        endpoint: info.endpoint,
        peer,
        replaced_protocol: None,
    })
}

fn open_proxy_stream(
    manager: &SessionManager,
    stream: Stream,
    info: SessionInfo,
) -> Result<ProxyOutput, ConnectionError> {
    let peer = manager.watch(&stream).map_err(ConnectionError::retryable)?;
    Ok(ProxyOutput::Stream {
        stream,
        session_id: info.session_id.0,
        endpoint: info.endpoint,
        peer,
        replaced_protocol: None,
    })
}

#[expect(
    clippy::too_many_lines,
    reason = "The proxy dispatch keeps each operation with its workspace resolution, session target, and the reply or stream it must produce."
)]
fn prepare_proxy(
    request: ProxyRequest,
    manager: &SessionManager,
    filesystem: &dyn FileSystem,
    host: &dyn Platform,
    confirm: impl FnOnce(&SessionInfo) -> Result<bool, ConnectionError>,
) -> Result<ProxyOutput, ConnectionError> {
    let result = match request.operation {
        ProxyOperation::PluginCall { session_id } => {
            return manager
                .open_plugin(session_id)
                .map(ProxyOutput::Plugin)
                .map_err(ConnectionError::non_retryable);
        }
        ProxyOperation::AttachSession {
            session_id,
            opening,
        } => return attach_proxy_session(&session_id, opening, manager, filesystem, host, confirm),
        ProxyOperation::Attach {
            workspace,
            files,
            config,
        } => {
            let workspace = workspace_path(&workspace, filesystem, host)?;
            let config = proxy_config(config, filesystem, host);
            let files = files.into_iter().map(PathBuf::from).collect::<Vec<_>>();
            let endpoint = manager
                .endpoint_for_workspace(&workspace)
                .map_err(ConnectionError::retryable)?;
            let (stream, info) = manager.open_workspace_with_confirmation(
                &workspace,
                &endpoint,
                config.as_deref(),
                &files,
                confirm,
            )?;
            return open_proxy_stream(manager, stream, info);
        }
        ProxyOperation::CreateAndAttach {
            name,
            workspace,
            config,
        } => {
            let workspace = workspace_path(&workspace, filesystem, host)?;
            let config = proxy_config(config, filesystem, host);
            let (stream, info) =
                manager.create_named_for_attach(&name, &workspace, config.as_deref())?;
            return open_proxy_stream(manager, stream, info);
        }
        ProxyOperation::RecreateAndAttach {
            name,
            workspace,
            config,
        } => {
            let workspace = workspace_path(&workspace, filesystem, host)?;
            let config = config.as_deref().map(Path::new);
            let (stream, info) = if let Some(name) = name {
                manager.create_named_for_attach(&name, &workspace, config)?
            } else {
                let endpoint = manager
                    .endpoint_for_workspace(&workspace)
                    .map_err(ConnectionError::retryable)?;
                manager.start_pending(&workspace, &endpoint, config, &[], None)?
            };
            return open_proxy_stream(manager, stream, info);
        }
        ProxyOperation::List | ProxyOperation::Status => manager
            .entries()
            .map(|sessions| ProxyResponse::Sessions { sessions }),
        ProxyOperation::WorkspaceSessions { workspace } => manager
            .workspace_sessions(&workspace_path(&workspace, filesystem, host)?)
            .map(|sessions| ProxyResponse::Sessions { sessions }),
        ProxyOperation::Start {
            workspace,
            config,
            files,
            name,
        } => {
            let workspace = workspace_path(&workspace, filesystem, host)?;
            let config = proxy_config(config, filesystem, host);
            let files = files.into_iter().map(PathBuf::from).collect::<Vec<_>>();
            manager
                .create(&workspace, config.as_deref(), &files, name.as_deref())
                .map(|session| ProxyResponse::Session { session })
        }
        ProxyOperation::Stop { target, force } => {
            let target = match target {
                StopTarget::Session(id) => manager.resolve(&id)?,
                StopTarget::Workspace(workspace) => SessionTarget::Endpoint(
                    manager
                        .endpoint_for_workspace(&workspace_path(&workspace, filesystem, host)?)
                        .map_err(ConnectionError::retryable)?,
                ),
            };
            manager
                .stop_target(&target, force)
                .map(|()| ProxyResponse::Stopped)
        }
        ProxyOperation::StopInstance {
            endpoint,
            session_id,
        } => {
            let target = manager.session_at(Path::new(&endpoint), session_id)?;
            manager
                .stop_target(&target, false)
                .map(|()| ProxyResponse::Stopped)
        }
        ProxyOperation::RestartInstance {
            endpoint,
            session_id,
            config,
        } => {
            let target = manager.session_at(Path::new(&endpoint), session_id)?;
            let config = proxy_config(config, filesystem, host);
            manager
                .restart_target(&target, None, config.as_deref(), false, None)
                .map(|session| ProxyResponse::Session { session })
        }
        ProxyOperation::Restart {
            session_id,
            workspace,
            config,
            force,
        } => {
            let workspace = workspace
                .as_deref()
                .map(|path| workspace_path(path, filesystem, host))
                .transpose()?;
            let target = if let Some(id) = &session_id {
                manager.resolve(id)?
            } else {
                SessionTarget::Endpoint(
                    manager
                        .endpoint_for_workspace(
                            workspace
                                .as_deref()
                                .context("restart needs a workspace or session ID")
                                .map_err(ConnectionError::non_retryable)?,
                        )
                        .map_err(ConnectionError::retryable)?,
                )
            };
            let config = proxy_config(config, filesystem, host);
            manager
                .restart_target(
                    &target,
                    workspace.as_deref(),
                    config.as_deref(),
                    force,
                    session_id.as_deref(),
                )
                .map(|session| ProxyResponse::Session { session })
        }
    };
    result
        .map(ProxyOutput::Response)
        .map_err(ConnectionError::retryable)
}

fn bridge(
    mut input: BufReader<impl Read + Send + 'static>,
    mut output: impl Write,
    mut stream: Stream,
    peer: &dyn ProcessWait,
    wait_for_session: impl Fn(&SessionId) -> Result<()>,
) -> Result<()> {
    stream.set_nonblocking(false)?;
    let mut outgoing = stream.try_clone()?;
    std::thread::Builder::new()
        .name("zess-proxy-input".into())
        .spawn(move || {
            let _ = io::copy(&mut input, &mut outgoing);
            let _ = outgoing.shutdown(Shutdown::Write);
        })?;
    let result = (|| {
        let mut reader = BufReader::new(&mut stream);
        while let Some(frame) =
            zess_ipc::framing::read(&mut reader, zess_protocol::MAX_MESSAGE_BYTES)?
        {
            let message: zess_protocol::ServerMessage = zess_ipc::framing::decode(&frame)?;
            let ending = matches!(
                &message,
                zess_protocol::ServerMessage::Detached {
                    disposition: zess_protocol::ClientExitDisposition::Stopping
                } | zess_protocol::ServerMessage::Exited
                    | zess_protocol::ServerMessage::RestartReady {
                        plan: zess_protocol::RestartPlan::Session { .. },
                    }
            );
            if ending {
                anyhow::ensure!(
                    peer.wait(Duration::from_secs(10))?,
                    "remote session did not exit within 10 seconds"
                );
                if let zess_protocol::ServerMessage::RestartReady {
                    plan: zess_protocol::RestartPlan::Session { session_id },
                } = &message
                {
                    wait_for_session(session_id)?;
                }
            }
            output.write_all(&frame)?;
            output.flush()?;
            if ending {
                break;
            }
        }
        Ok(())
    })();
    let _ = stream.shutdown(Shutdown::Both);
    result
}

pub fn path_string(path: &Path) -> Result<String> {
    path.to_str()
        .context("remote paths must be valid UTF-8")
        .map(str::to_owned)
}
