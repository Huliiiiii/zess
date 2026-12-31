use std::{
    ffi::OsString,
    fmt,
    io::{self, BufReader, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, mpsc},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use zess_error::ErrorReport;
use zess_ipc::platform::{
    DaemonControl, DaemonHandle, DaemonSpec, NativeDaemonControl, ProcessStop, ProcessWait,
};
use zess_ipc::{LocalIpc, NativeLocalIpc, ServerId, SocketPath, Stream, framing};
use zess_platform::{CancellationToken, FileSystem, NativeFileSystem, NativePlatform, Platform};
use zess_protocol::{
    ClientMessage, ConnectionError, MAX_INPUT_BYTES, ServerInstanceId, ServerMessage, SessionId,
    VersionInfo,
};
use zess_session::SessionLifetime;

mod replacement;
#[cfg(test)]
mod tests;

pub(crate) const STARTUP_NOTIFY_ARG: &str = "--startup-notify";
pub(crate) const RESTORE_ARG: &str = "--restore-session";

pub(crate) type DaemonStartup = Result<ServerMessage, ErrorReport>;

#[derive(Debug)]
struct IncompleteManagementResponse;

impl fmt::Display for IncompleteManagementResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("server returned an incomplete management response")
    }
}

#[derive(Clone, Debug, Default)]
struct SessionManagement {
    pending: bool,
    stop_for_replacement: bool,
    prepare_restart: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionInfo {
    #[serde(flatten)]
    pub version: VersionInfo,
    pub id: String,
    pub endpoint: String,
    pub session_id: SessionId,
    pub name: Option<String>,
    pub server_instance: ServerInstanceId,
    pub workspace: String,
    pub pid: u32,
    pub attached: bool,
    pub modified: bool,
    #[serde(skip)]
    management: SessionManagement,
}

pub enum SessionTarget {
    Endpoint(SocketPath),
    Instance { endpoint: SocketPath, id: SessionId },
}

impl SessionTarget {
    fn instance(info: SessionInfo) -> Self {
        Self::Instance {
            endpoint: SocketPath::from(PathBuf::from(info.endpoint)),
            id: info.session_id,
        }
    }

    pub const fn endpoint(&self) -> &SocketPath {
        match self {
            Self::Endpoint(endpoint) | Self::Instance { endpoint, .. } => endpoint,
        }
    }

    fn check_identity(&self, info: &SessionInfo) -> Result<(), ConnectionError> {
        if let Self::Instance { id, .. } = self
            && info.session_id != *id
        {
            return Err(ConnectionError::non_retryable(anyhow!(
                "session {} is no longer available",
                id.0
            )));
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct SessionManager {
    filesystem: Arc<dyn FileSystem>,
    ipc: Arc<dyn LocalIpc>,
    daemons: Arc<dyn DaemonControl>,
    host: Arc<dyn Platform>,
    development_build_id: Arc<OnceLock<String>>,
    cancellation: Option<CancellationToken>,
}

impl SessionManager {
    pub fn native() -> Self {
        Self::new(
            Arc::new(NativeFileSystem),
            Arc::new(NativeLocalIpc),
            Arc::new(NativeDaemonControl),
            Arc::new(NativePlatform),
        )
    }

    pub fn new(
        filesystem: Arc<dyn FileSystem>,
        ipc: Arc<dyn LocalIpc>,
        daemons: Arc<dyn DaemonControl>,
        host: Arc<dyn Platform>,
    ) -> Self {
        Self {
            filesystem,
            ipc,
            daemons,
            host,
            development_build_id: Arc::default(),
            cancellation: None,
        }
    }

    #[must_use]
    pub fn with_cancellation(mut self, cancellation: CancellationToken) -> Self {
        self.cancellation = Some(cancellation);
        self
    }

    fn check_cancellation(&self) -> Result<()> {
        if let Some(cancellation) = &self.cancellation {
            cancellation.check()?;
        }
        Ok(())
    }

    fn request_interval(&self, deadline: Instant) -> Result<Duration> {
        self.check_cancellation()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "server management request timed out",
            )
            .into());
        }
        Ok(remaining.min(Duration::from_millis(50)))
    }

    fn request(&self, endpoint: &SocketPath, message: &ClientMessage) -> Result<ServerMessage> {
        self.check_cancellation()?;
        let mut stream = self
            .ipc
            .connect(endpoint)
            .with_context(|| format!("connect to server at {}", endpoint.display()))?;
        if !matches!(message, ClientMessage::Status) {
            self.handshake(&mut stream)?;
        }
        self.request_on(&mut stream, message)
    }

    fn build_id(&self) -> Result<&str> {
        if let Some(build_id) = zess_build::BUILD_VERSION {
            return Ok(build_id);
        }
        if let Some(build_id) = self.development_build_id.get() {
            return Ok(build_id);
        }
        let build_id = zess_build::development_version(&self.host.helper_executable()?)?;
        Ok(self.development_build_id.get_or_init(|| build_id))
    }

    pub(crate) fn check_protocol(&self, peer: &VersionInfo) -> Result<(), ConnectionError> {
        Ok(
            VersionInfo::new(self.build_id().map_err(ConnectionError::retryable)?)
                .check_compatible(peer)?,
        )
    }

    fn handshake_as(&self, stream: &mut Stream, version: &VersionInfo) -> Result<()> {
        self.request_on(
            stream,
            &ClientMessage::Hello {
                version: version.clone(),
            },
        )
        .and_then(|reply| match reply {
            ServerMessage::Hello { version: peer } => {
                version.check_compatible(&peer).map_err(Into::into)
            }
            _ => Err(anyhow::anyhow!("unexpected server handshake")),
        })
    }

    fn handshake(&self, stream: &mut Stream) -> Result<()> {
        let version = VersionInfo::new(self.build_id()?);
        self.handshake_as(stream, &version)
    }

    fn request_on(&self, stream: &mut Stream, message: &ClientMessage) -> Result<ServerMessage> {
        self.send_request(stream, message)?;
        self.read_response(
            stream,
            &mut framing::Decoder::default(),
            Instant::now() + Duration::from_secs(2),
            MAX_INPUT_BYTES,
        )
    }

    fn send_request(&self, stream: &mut Stream, message: &ClientMessage) -> Result<()> {
        self.check_cancellation()?;
        let message = framing::encode(message)?;
        ensure!(
            message.len() <= MAX_INPUT_BYTES,
            "management request exceeds the 1 MiB limit"
        );
        let mut pending = message.as_slice();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !pending.is_empty() {
            stream.set_write_timeout(Some(self.request_interval(deadline)?))?;
            match stream.write(pending) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "server management connection stopped accepting input",
                    )
                    .into());
                }
                Ok(written) => pending = &pending[written..],
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::Interrupted
                            | io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                    ) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    fn read_response<T: serde::de::DeserializeOwned>(
        &self,
        stream: &mut Stream,
        response: &mut framing::Decoder,
        deadline: Instant,
        maximum: usize,
    ) -> Result<T> {
        let mut buffer = [0; 4096];
        let mut received = false;
        loop {
            self.check_cancellation()?;
            if let Some(message) = response
                .decode_next()
                .context("decode server management response")?
            {
                return Ok(message);
            }
            stream.set_read_timeout(Some(self.request_interval(deadline)?))?;
            match stream.read(&mut buffer) {
                Ok(0) if !received => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "server did not return a management response",
                    )
                    .into());
                }
                Ok(0) => return Err(anyhow!(IncompleteManagementResponse)),
                Ok(read) => {
                    received = true;
                    response.push(&buffer[..read], maximum)?;
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::Interrupted
                            | io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                    ) => {}
                Err(error)
                    if received
                        && matches!(
                            error.kind(),
                            io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                        ) =>
                {
                    return Err(error).context(IncompleteManagementResponse);
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn decode_status(endpoint: &SocketPath, status: ServerMessage) -> Result<SessionInfo> {
        match status {
            ServerMessage::Status {
                version,
                session_id,
                name,
                server_instance,
                workspace,
                pid,
                attached,
                modified,
                pending,
                stop_for_replacement,
                prepare_restart,
                ..
            } => Ok(SessionInfo {
                version,
                id: endpoint.server_id().map_or_else(
                    || endpoint.as_path().to_string_lossy().into_owned(),
                    |id| id.to_string(),
                ),
                endpoint: endpoint.as_path().to_string_lossy().into_owned(),
                session_id,
                name,
                server_instance,
                workspace,
                pid,
                attached,
                modified,
                management: SessionManagement {
                    pending,
                    stop_for_replacement,
                    prepare_restart,
                },
            }),
            ServerMessage::Rejected { reason } => bail!("{reason}"),
            _ => bail!("unexpected management response from {}", endpoint.display()),
        }
    }

    fn status(&self, endpoint: &SocketPath) -> Result<SessionInfo> {
        Self::decode_status(endpoint, self.request(endpoint, &ClientMessage::Status)?)
    }

    fn require_published(endpoint: &SocketPath, info: SessionInfo) -> Result<SessionInfo> {
        ensure!(
            !info.management.pending,
            "a session is awaiting its first attach at {}",
            endpoint.display()
        );
        Ok(info)
    }

    pub fn inspect(&self, endpoint: &SocketPath) -> Result<SessionInfo> {
        Self::require_published(endpoint, self.status(endpoint)?)
    }

    pub(crate) fn inspect_target(&self, target: &SessionTarget) -> Result<SessionInfo> {
        let info = self.inspect(target.endpoint())?;
        target.check_identity(&info)?;
        Ok(info)
    }

    pub(crate) fn open_plugin(&self, session_id: SessionId) -> Result<Stream> {
        self.check_cancellation()?;
        for endpoint in self.ipc.discover()? {
            let Some(info) = self.inspect_existing(&endpoint)? else {
                continue;
            };
            if info.session_id != session_id || info.management.pending {
                continue;
            }
            let mut stream = self.connect(&endpoint)?;
            self.handshake(&mut stream)?;
            let request = ClientMessage::PluginCall {
                expected_instance: info.server_instance,
                session_id,
            };
            return match self.request_on(&mut stream, &request)? {
                ServerMessage::PluginReady => {
                    stream.set_read_timeout(None)?;
                    stream.set_write_timeout(None)?;
                    Ok(stream)
                }
                ServerMessage::Rejected { reason } => bail!("{reason}"),
                _ => bail!("unexpected response to plugin call"),
            };
        }
        bail!("unknown session ID: {}", session_id.0)
    }

    pub fn entries(&self) -> Result<Vec<SessionInfo>> {
        self.check_cancellation()?;
        let mut entries = Vec::new();
        for endpoint in self.ipc.discover()? {
            self.check_cancellation()?;
            if let Some(info) = self.inspect_existing(&endpoint)?
                && !info.management.pending
            {
                entries.push(info);
            }
            self.check_cancellation()?;
        }
        self.check_cancellation()?;
        Ok(entries)
    }

    fn inspect_existing(&self, endpoint: &SocketPath) -> Result<Option<SessionInfo>> {
        match self.status(endpoint) {
            Ok(info) => Ok(Some(info)),
            Err(error) if error.is::<IncompleteManagementResponse>() => Err(error),
            Err(error) => {
                let kind = error.downcast_ref::<io::Error>().map(io::Error::kind);
                if matches!(
                    kind,
                    Some(io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused)
                ) {
                    return Ok(None);
                }
                if matches!(
                    kind,
                    Some(
                        io::ErrorKind::UnexpectedEof
                            | io::ErrorKind::BrokenPipe
                            | io::ErrorKind::ConnectionReset
                    )
                ) {
                    if !self.ipc.is_present(endpoint)? {
                        return Ok(None);
                    }
                    // A Unix socket path can remain after its listener closes.
                    #[cfg(unix)]
                    if self.ipc.connect(endpoint).is_err_and(|error| {
                        matches!(
                            error.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                        )
                    }) {
                        return Ok(None);
                    }
                }
                Err(error)
            }
        }
    }

    pub fn endpoint_for_workspace(&self, workspace: &Path) -> Result<SocketPath> {
        self.check_cancellation()?;
        self.ipc.for_workspace(workspace)
    }

    pub fn connect(&self, endpoint: &SocketPath) -> Result<Stream> {
        self.check_cancellation()?;
        let stream = self.ipc.connect(endpoint).context("connect session")?;
        self.check_cancellation()?;
        Ok(stream)
    }

    pub fn watch(&self, stream: &Stream) -> Result<Box<dyn ProcessWait>> {
        self.daemons.watch(stream)
    }

    pub fn workspace_sessions(&self, workspace: &Path) -> Result<Vec<SessionInfo>> {
        let workspace = self
            .filesystem
            .canonicalize(workspace)
            .context("open workspace directory")?;
        Ok(self
            .entries()?
            .into_iter()
            .filter(|info| Path::new(&info.workspace) == workspace)
            .collect())
    }

    pub(crate) fn session_at(
        &self,
        endpoint: &Path,
        id: SessionId,
    ) -> Result<SessionTarget, ConnectionError> {
        let endpoint = self
            .ipc
            .discover()
            .map_err(ConnectionError::retryable)?
            .into_iter()
            .find(|candidate| candidate.as_path() == endpoint)
            .ok_or_else(|| {
                ConnectionError::non_retryable(anyhow!("session {} is no longer available", id.0))
            })?;
        Ok(SessionTarget::Instance { endpoint, id })
    }

    pub fn resolve(&self, id: &str) -> Result<SessionTarget, ConnectionError> {
        self.check_cancellation()
            .map_err(ConnectionError::non_retryable)?;
        let named = self
            .ipc
            .by_id(ServerId::for_name(id))
            .map_err(ConnectionError::retryable)?;
        if self
            .ipc
            .is_present(&named)
            .map_err(ConnectionError::retryable)?
        {
            return Ok(SessionTarget::Endpoint(named));
        }
        let mut first_error = None;
        for endpoint in self.ipc.discover().map_err(ConnectionError::retryable)? {
            self.check_cancellation()
                .map_err(ConnectionError::non_retryable)?;
            let status = self.inspect_existing(&endpoint);
            self.check_cancellation()
                .map_err(ConnectionError::non_retryable)?;
            let info = match status {
                Ok(Some(info)) if !info.management.pending => info,
                Ok(_) => continue,
                Err(error) => {
                    first_error.get_or_insert(error);
                    continue;
                }
            };
            if info.session_id.0 == id {
                return Ok(SessionTarget::instance(info));
            }
            if info.id.eq_ignore_ascii_case(id) || info.name.as_deref() == Some(id) {
                return Ok(SessionTarget::Endpoint(SocketPath::from(PathBuf::from(
                    info.endpoint,
                ))));
            }
        }
        self.check_cancellation()
            .map_err(ConnectionError::non_retryable)?;
        if let Some(error) = first_error {
            return Err(ConnectionError::retryable(error));
        }
        if let Ok(id) = id.parse() {
            return self
                .ipc
                .by_id(id)
                .map(SessionTarget::Endpoint)
                .map_err(ConnectionError::retryable);
        }
        Err(ConnectionError::non_retryable(anyhow!(
            "unknown session: {id}"
        )))
    }

    fn check_workspace(&self, info: &SessionInfo, workspace: &Path) -> Result<(), ConnectionError> {
        self.check_cancellation()
            .map_err(ConnectionError::non_retryable)?;
        if Path::new(&info.workspace) != workspace {
            return Err(ConnectionError::non_retryable(anyhow!(
                "server workspace is {}; refusing to use it in {}",
                info.workspace,
                workspace.display()
            )));
        }
        Ok(())
    }

    fn launch(
        &self,
        workspace: &Path,
        endpoint: &SocketPath,
        config: Option<&Path>,
        files: &[PathBuf],
        name: Option<&str>,
        lifetime: SessionLifetime,
    ) -> Result<DaemonHandle, ConnectionError> {
        self.check_cancellation()
            .map_err(ConnectionError::non_retryable)?;
        let workspace = self
            .filesystem
            .canonicalize(workspace)
            .context("open workspace directory")
            .map_err(ConnectionError::retryable)?;
        if self
            .inspect_existing(endpoint)
            .map_err(ConnectionError::retryable)?
            .is_some()
        {
            return Err(match (lifetime, name) {
                (SessionLifetime::Pending, Some(name)) => {
                    ConnectionError::non_retryable(anyhow!("a session named {name} already exists"))
                }
                _ => ConnectionError::retryable(anyhow!(
                    "session already exists at {}",
                    endpoint.display()
                )),
            });
        }
        self.check_cancellation()
            .map_err(ConnectionError::non_retryable)?;
        self.ipc
            .prepare(endpoint)
            .map_err(ConnectionError::retryable)?;
        let mut args = Self::daemon_args(&workspace, endpoint, config, name, lifetime, None);
        args.push("--".into());
        args.extend(files.iter().map(|path| path.as_os_str().to_owned()));
        self.spawn_daemon(endpoint, args, None)
    }

    fn daemon_args(
        workspace: &Path,
        endpoint: &SocketPath,
        config: Option<&Path>,
        name: Option<&str>,
        lifetime: SessionLifetime,
        handoff: Option<&Path>,
    ) -> Vec<OsString> {
        let mut args = vec!["server".into(), STARTUP_NOTIFY_ARG.into()];
        if let Some(path) = handoff {
            args.extend([RESTORE_ARG.into(), path.as_os_str().to_owned()]);
        }
        args.extend([
            "--workspace".into(),
            workspace.as_os_str().to_owned(),
            "--socket".into(),
            endpoint.as_path().as_os_str().to_owned(),
        ]);
        if let Some(config) = config {
            args.extend(["--config".into(), config.as_os_str().to_owned()]);
        }
        if let Some(name) = name {
            args.extend(["--session-name".into(), name.into()]);
        }
        if matches!(lifetime, SessionLifetime::Pending) {
            args.push("--pending-attach".into());
        }
        args
    }

    fn spawn_daemon(
        &self,
        endpoint: &SocketPath,
        args: Vec<OsString>,
        program: Option<&Path>,
    ) -> Result<DaemonHandle, ConnectionError> {
        let program = match program {
            Some(path) => path.to_owned(),
            None => self
                .host
                .installed_executable()
                .map_err(ConnectionError::retryable)?,
        };
        let specification = DaemonSpec {
            program,
            args,
            cwd: Some(
                self.host
                    .current_dir()
                    .map_err(ConnectionError::retryable)?,
            ),
            log_path: self.ipc.log_path(endpoint),
            notify_startup: true,
        };
        self.check_cancellation()
            .map_err(ConnectionError::non_retryable)?;
        self.daemons
            .spawn(&specification)
            .context("start editor server")
            .map_err(ConnectionError::retryable)
    }

    fn wait_for_daemon(
        &self,
        endpoint: &SocketPath,
        server: &mut DaemonHandle,
    ) -> Result<SessionInfo> {
        self.check_cancellation()?;
        let startup = server
            .take_startup_reader()
            .context("missing daemon startup pipe")?;
        let (send_outcome, startup_outcome) = mpsc::channel();
        thread::Builder::new()
            .name("zess-daemon-startup".into())
            .spawn(move || {
                let result = framing::read(&mut BufReader::new(startup), 1024 * 1024);
                let _ = send_outcome.send(result);
            })?;
        let deadline = Instant::now() + Duration::from_secs(20);
        let log = self.ipc.log_path(endpoint);
        loop {
            self.check_cancellation()?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!("server startup timed out; see {}", log.display());
            }
            let timeout = if self.cancellation.is_some() {
                remaining.min(Duration::from_millis(50))
            } else {
                remaining
            };
            let result = match startup_outcome.recv_timeout(timeout) {
                Ok(result) => result,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(error) => return Err(error).context("wait for daemon startup"),
            };
            self.check_cancellation()?;
            let message = result.context("read daemon startup notification")?;
            let Some(message) = message else {
                if let Some(status) = server.try_wait()? {
                    bail!("server exited ({status}); see {}", log.display());
                }
                bail!(
                    "server closed its startup pipe before reporting readiness; see {}",
                    log.display()
                );
            };
            let startup: DaemonStartup =
                framing::decode(&message).context("decode daemon startup notification")?;
            match startup {
                Ok(status) => {
                    let info = Self::decode_status(endpoint, status)?;
                    ensure!(info.pid == server.id(), "unexpected daemon startup PID");
                    return Ok(info);
                }
                Err(reason) => {
                    return Err(anyhow::Error::new(reason)
                        .context(format!("server startup failed (see {})", log.display())));
                }
            }
        }
    }

    fn finish_start<T>(
        &self,
        workspace: &Path,
        endpoint: &SocketPath,
        mut server: DaemonHandle,
        on_ready: impl FnOnce(SessionInfo) -> Result<T, ConnectionError>,
    ) -> Result<T, ConnectionError> {
        let opened = self
            .wait_for_daemon(endpoint, &mut server)
            .map_err(ConnectionError::retryable)
            .and_then(|info| {
                self.check_workspace(&info, workspace)?;
                on_ready(info)
            });
        match opened {
            Ok(session) => {
                server
                    .reap()
                    .context("watch daemon exit")
                    .map_err(ConnectionError::retryable)?;
                Ok(session)
            }
            Err(error) => {
                if let Err(cleanup) = server.terminate() {
                    return Err(
                        error.context(format!("terminate newly started daemon: {cleanup:#}"))
                    );
                }
                // The IPC backend checks whether another server now owns this endpoint.
                let _ = self.ipc.remove_stale(endpoint);
                Err(error)
            }
        }
    }

    fn start_named(
        &self,
        workspace: &Path,
        endpoint: &SocketPath,
        config: Option<&Path>,
        files: &[PathBuf],
        name: Option<&str>,
    ) -> Result<SessionInfo> {
        let server = self
            .launch(
                workspace,
                endpoint,
                config,
                files,
                name,
                SessionLifetime::Retained,
            )
            .map_err(ConnectionError::into_cause)?;
        self.finish_start(workspace, endpoint, server, Ok)
            .map_err(ConnectionError::into_cause)
    }

    pub(crate) fn start_pending(
        &self,
        workspace: &Path,
        endpoint: &SocketPath,
        config: Option<&Path>,
        files: &[PathBuf],
        name: Option<&str>,
    ) -> Result<(Stream, SessionInfo), ConnectionError> {
        let server = self.launch(
            workspace,
            endpoint,
            config,
            files,
            name,
            SessionLifetime::Pending,
        )?;
        self.finish_start(workspace, endpoint, server, |started| {
            if !started.management.pending {
                return Err(ConnectionError::retryable(anyhow!(
                    "the new session was published before its first attach"
                )));
            }
            self.check_protocol(&started.version)?;
            let mut stream = self.connect(endpoint).map_err(ConnectionError::retryable)?;
            let claimed = Self::decode_status(
                endpoint,
                self.request_on(
                    &mut stream,
                    &ClientMessage::ClaimPendingSession { pid: started.pid },
                )
                .map_err(ConnectionError::retryable)?,
            )
            .map_err(ConnectionError::retryable)?;
            if !claimed.management.pending || claimed.server_instance != started.server_instance {
                return Err(ConnectionError::retryable(anyhow!(
                    "the provisional session changed while opening the workspace"
                )));
            }
            stream
                .set_read_timeout(None)
                .map_err(ConnectionError::retryable)?;
            stream
                .set_write_timeout(None)
                .map_err(ConnectionError::retryable)?;
            self.check_cancellation()
                .map_err(ConnectionError::non_retryable)?;
            Ok((stream, claimed))
        })
    }

    pub fn open_workspace(
        &self,
        workspace: &Path,
        endpoint: &SocketPath,
        config: Option<&Path>,
        files: &[PathBuf],
    ) -> Result<(Stream, SessionInfo), ConnectionError> {
        self.open_workspace_with_confirmation(workspace, endpoint, config, files, |_| Ok(false))
    }

    pub(crate) fn open_workspace_with_confirmation(
        &self,
        workspace: &Path,
        endpoint: &SocketPath,
        config: Option<&Path>,
        files: &[PathBuf],
        confirm: impl FnOnce(&SessionInfo) -> Result<bool, ConnectionError>,
    ) -> Result<(Stream, SessionInfo), ConnectionError> {
        self.check_cancellation()
            .map_err(ConnectionError::non_retryable)?;
        let workspace = self
            .filesystem
            .canonicalize(workspace)
            .context("open workspace directory")
            .map_err(ConnectionError::retryable)?;
        let matches = self
            .workspace_sessions(&workspace)
            .map_err(ConnectionError::retryable)?;
        let existing = match matches.as_slice() {
            [info] => Some(info.clone()),
            [] => self
                .inspect_existing(endpoint)
                .map_err(ConnectionError::retryable)?,
            _ => {
                return Err(ConnectionError::non_retryable(anyhow!(
                    "multiple sessions exist for {}; select one explicitly",
                    workspace.display()
                )));
            }
        };
        if let Some(info) = existing {
            self.check_workspace(&info, &workspace)?;
            if info.management.pending {
                return Err(ConnectionError::retryable(anyhow!(
                    "the workspace session is awaiting its first attach"
                )));
            }
            if info.version.protocol_version != zess_protocol::PROTOCOL_VERSION {
                let selected = self.connect_or_replace_selected(
                    &SessionTarget::instance(info),
                    config,
                    confirm,
                )?;
                return Ok((selected.stream, selected.info));
            }
            let stream = self
                .connect(&SocketPath::from(PathBuf::from(&info.endpoint)))
                .map_err(ConnectionError::retryable)?;
            return Ok((stream, info));
        }

        self.start_pending(&workspace, endpoint, config, files, None)
    }

    pub fn create_named_for_attach(
        &self,
        name: &str,
        workspace: &Path,
        config: Option<&Path>,
    ) -> Result<(Stream, SessionInfo), ConnectionError> {
        if name.is_empty() {
            return Err(ConnectionError::non_retryable(anyhow!(
                "session name cannot be empty"
            )));
        }
        let endpoint = self
            .ipc
            .by_id(ServerId::for_name(name))
            .map_err(ConnectionError::retryable)?;
        self.start_pending(workspace, &endpoint, config, &[], Some(name))
    }

    pub fn create(
        &self,
        workspace: &Path,
        config: Option<&Path>,
        files: &[PathBuf],
        name: Option<&str>,
    ) -> Result<SessionInfo> {
        let workspace = self
            .filesystem
            .canonicalize(workspace)
            .context("open workspace directory")?;
        let endpoint = if let Some(name) = name {
            if name.is_empty() {
                bail!("session name cannot be empty");
            }
            self.ipc.by_id(ServerId::for_name(name))?
        } else {
            if !self.workspace_sessions(&workspace)?.is_empty() {
                bail!("a session already exists for {}", workspace.display());
            }
            self.endpoint_for_workspace(&workspace)?
        };
        self.start_named(&workspace, &endpoint, config, files, name)
    }

    fn connect_with_peer(&self, endpoint: &SocketPath) -> Result<(Stream, Box<dyn ProcessStop>)> {
        self.check_cancellation()?;
        self.daemons.connect_for_stop(self.ipc.as_ref(), endpoint)
    }

    fn status_on(&self, endpoint: &SocketPath, mut stream: Stream) -> Result<SessionInfo> {
        let status = self.request_on(&mut stream, &ClientMessage::Status)?;
        Self::require_published(endpoint, Self::decode_status(endpoint, status)?)
    }

    fn reconnect_peer(
        &self,
        endpoint: &SocketPath,
        process: &dyn ProcessStop,
        operation: &str,
    ) -> Result<Stream> {
        // Status closes its connection, so check the peer of the new stream.
        let stream = self.connect(endpoint)?;
        ensure!(
            process.is_peer(&stream)?,
            "session changed during {operation} at {}",
            endpoint.display()
        );
        Ok(stream)
    }

    pub(crate) fn connect_selected(
        &self,
        target: &SessionTarget,
    ) -> Result<(Stream, SessionInfo, Box<dyn ProcessStop>), ConnectionError> {
        let endpoint = target.endpoint();
        let (stream, process) = self
            .connect_with_peer(endpoint)
            .map_err(ConnectionError::retryable)?;
        let info = self
            .status_on(endpoint, stream)
            .map_err(ConnectionError::retryable)?;
        target.check_identity(&info)?;
        let stream = self
            .reconnect_peer(endpoint, process.as_ref(), "connect")
            .map_err(ConnectionError::retryable)?;
        Ok((stream, info, process))
    }

    fn wait_for_stop(&self, process: &dyn ProcessStop) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            self.check_cancellation()?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!("timed out waiting for server process to exit");
            }
            if process.wait(remaining.min(Duration::from_millis(50)))? {
                return Ok(());
            }
        }
    }

    fn status_for_stop(
        &self,
        target: &SessionTarget,
        stream: Stream,
        allow_unresponsive: bool,
    ) -> Result<Option<SessionInfo>> {
        match self.status_on(target.endpoint(), stream) {
            Ok(info) => {
                target.check_identity(&info)?;
                Ok(Some(info))
            }
            Err(error)
                if allow_unresponsive
                    && matches!(target, SessionTarget::Endpoint(_))
                    && error
                        .downcast_ref::<io::Error>()
                        .is_some_and(|error| error.kind() == io::ErrorKind::TimedOut) =>
            {
                self.check_cancellation()?;
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    fn stop_on(
        &self,
        endpoint: &SocketPath,
        mut stream: Stream,
        process: &dyn ProcessStop,
        info: &SessionInfo,
        force: bool,
    ) -> Result<()> {
        // A compatible explicit Stop can disconnect clean terminals, even
        // those that attached after Status. StopForReplacement protects them.
        if info.management.stop_for_replacement
            && (force || info.version.protocol_version != zess_protocol::PROTOCOL_VERSION)
        {
            self.stop_for_replacement(stream, info, force)?;
            return self.wait_for_stop(process);
        }

        self.check_cancellation()?;
        let response = self
            .handshake(&mut stream)
            .and_then(|()| self.request_on(&mut stream, &ClientMessage::Stop { force }));
        self.check_cancellation()?;
        match response {
            Ok(ServerMessage::Exited) => {}
            Ok(ServerMessage::Rejected { reason }) => bail!("{reason}"),
            Ok(_) => bail!("unexpected management response from {}", endpoint.display()),
            Err(error) if force => {
                process.terminate().with_context(|| {
                    format!("management request failed ({error:#}); stop original server process")
                })?;
                return self.check_cancellation();
            }
            Err(error) => return Err(error),
        }
        self.wait_for_stop(process)
    }

    pub fn stop(&self, endpoint: &SocketPath, force: bool) -> Result<()> {
        self.stop_target(&SessionTarget::Endpoint(endpoint.clone()), force)
    }

    pub fn stop_target(&self, target: &SessionTarget, force: bool) -> Result<()> {
        let endpoint = target.endpoint();
        let (stream, process) = self.connect_with_peer(endpoint)?;
        let Some(info) = self.status_for_stop(target, stream, force)? else {
            return process
                .terminate()
                .context("stop unresponsive server process");
        };
        let stream = self.reconnect_peer(endpoint, process.as_ref(), "stop")?;
        self.stop_on(endpoint, stream, process.as_ref(), &info, force)
    }

    pub(crate) fn prepare_replacement(spec: zess_session::RestartSpec<'_>) -> Result<SessionId> {
        let manager = Self::native();
        let args = Self::daemon_args(
            spec.workspace,
            spec.endpoint,
            spec.config,
            spec.name,
            SessionLifetime::Retained,
            Some(spec.handoff),
        );
        let server = manager
            .spawn_daemon(spec.endpoint, args, spec.program)
            .map_err(ConnectionError::into_cause)?;
        manager
            .finish_start(spec.workspace, spec.endpoint, server, |info| {
                if info.version.protocol_version != spec.protocol_version {
                    return Err(ConnectionError::non_retryable(anyhow!(
                        "replacement uses protocol {}, expected {}",
                        info.version.protocol_version,
                        spec.protocol_version
                    )));
                }
                Ok(info.session_id)
            })
            .map_err(ConnectionError::into_cause)
    }

    pub(crate) fn wait_for_replacement(
        &self,
        endpoint: &SocketPath,
        session_id: &SessionId,
    ) -> Result<SessionInfo> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(info) = self.inspect_existing(endpoint)? {
                ensure!(
                    info.session_id == *session_id,
                    "session changed during restart at {}",
                    endpoint.display()
                );
                return Self::require_published(endpoint, info);
            }
            ensure!(
                Instant::now() < deadline,
                "timed out waiting for the restored session at {}",
                endpoint.display()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn restart_with_restore(
        &self,
        endpoint: &SocketPath,
        process: &dyn ProcessStop,
        info: &SessionInfo,
        config: Option<&Path>,
        force: bool,
    ) -> Result<SessionInfo> {
        let mut stream = self.reconnect_peer(endpoint, process, "restart")?;
        let program = self.host.installed_executable()?;
        self.send_request(
            &mut stream,
            &ClientMessage::PrepareRestart {
                protocol_version: zess_protocol::PROTOCOL_VERSION,
                program,
                expected_session: info.session_id.clone(),
                expected_instance: info.server_instance.clone(),
                allow_attached: info.version.protocol_version == zess_protocol::PROTOCOL_VERSION,
                force,
                config: config
                    .map(|path| self.host.absolute_path(path))
                    .transpose()?,
            },
        )?;
        let reply = self.read_response(
            &mut stream,
            &mut framing::Decoder::default(),
            Instant::now() + Duration::from_secs(30),
            MAX_INPUT_BYTES,
        )?;
        let session_id = match reply {
            ServerMessage::RestartPrepared { session_id } => session_id,
            ServerMessage::Rejected { reason } => bail!("{reason}"),
            _ => bail!("unexpected restart response from {}", endpoint.display()),
        };
        drop(stream);
        self.wait_for_stop(process)?;
        self.wait_for_replacement(endpoint, &session_id)
    }

    pub fn restart(
        &self,
        endpoint: &SocketPath,
        workspace: Option<&Path>,
        config: Option<&Path>,
        force: bool,
    ) -> Result<SessionInfo> {
        self.restart_target(
            &SessionTarget::Endpoint(endpoint.clone()),
            workspace,
            config,
            force,
            None,
        )
    }

    pub fn restart_target(
        &self,
        target: &SessionTarget,
        workspace: Option<&Path>,
        config: Option<&Path>,
        force: bool,
        selector: Option<&str>,
    ) -> Result<SessionInfo> {
        let endpoint = target.endpoint();
        let (stream, process) = self.connect_with_peer(endpoint)?;
        let info = self.status_for_stop(target, stream, force && workspace.is_some())?;
        let current =
            self.filesystem
                .canonicalize(match &info {
                    Some(info) => Path::new(&info.workspace),
                    None => workspace
                        .context("workspace is required to restart an unresponsive session")?,
                })
                .context("open server workspace")?;
        if let Some(workspace) = workspace
            && self
                .filesystem
                .canonicalize(workspace)
                .context("open workspace directory")?
                != current
        {
            bail!(
                "server workspace is {}; refusing to restart it in {}",
                current.display(),
                workspace.display()
            );
        }
        if let Some(info) = &info
            && info.management.prepare_restart
        {
            return self.restart_with_restore(endpoint, process.as_ref(), info, config, force);
        }
        eprintln!(
            "The previous session could not provide a restoration snapshot; open buffers and layout will be reset."
        );
        let stream = self.reconnect_peer(endpoint, process.as_ref(), "restart")?;
        if let Some(info) = &info {
            self.stop_on(endpoint, stream, process.as_ref(), info, force)?;
        } else {
            drop(stream);
            process
                .terminate()
                .context("stop unresponsive server process")?;
        }
        let name = info
            .as_ref()
            .and_then(|info| info.name.as_deref())
            .or_else(|| {
                selector.filter(|name| {
                    endpoint
                        .server_id()
                        .is_some_and(|id| id.to_string() == ServerId::for_name(name).to_string())
                })
            });
        self.start_named(&current, endpoint, config, &[], name)
            .context("old session stopped; start replacement server")
    }
}
