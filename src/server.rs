use std::{
    io::{self, BufReader, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, mpsc},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use zess_ipc::platform::{
    DaemonControl, DaemonHandle, DaemonSpec, NativeDaemonControl, ProcessStop, ProcessWait,
};
use zess_ipc::{LocalIpc, NativeLocalIpc, ServerId, SocketPath, Stream, framing};
use zess_platform::{CancellationToken, FileSystem, NativeFileSystem, NativePlatform, Platform};
use zess_protocol::{
    ClientMessage, ConnectionError, ServerInstanceId, ServerMessage, SessionId, VersionInfo,
};
use zess_session::SessionLifetime;

pub(crate) const STARTUP_NOTIFY_ARG: &str = "--startup-notify";

pub(crate) type DaemonStartup = Result<ServerMessage, String>;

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
    pending: bool,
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

    fn request(&self, endpoint: &SocketPath, message: ClientMessage) -> Result<ServerMessage> {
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
        let build_id = zess_build::development_version(&self.host.current_exe()?)?;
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
            ClientMessage::Hello {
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

    fn request_on(&self, stream: &mut Stream, message: ClientMessage) -> Result<ServerMessage> {
        self.check_cancellation()?;
        let message = framing::encode(&message)?;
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
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut response = framing::Decoder::default();
        let mut buffer = [0; 4096];
        let mut received = false;
        loop {
            stream.set_read_timeout(Some(self.request_interval(deadline)?))?;
            match stream.read(&mut buffer) {
                Ok(0) if !received => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "server did not return a management response",
                    )
                    .into());
                }
                Ok(0) => bail!("server returned an incomplete management response"),
                Ok(read) => {
                    received = true;
                    response.push(&buffer[..read], 1024 * 1024)?;
                    if let Some(response) = response
                        .decode_next()
                        .context("decode server management response")?
                    {
                        self.check_cancellation()?;
                        return Ok(response);
                    }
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
                    bail!("server returned an incomplete management response: {error}");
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
                pending,
            }),
            ServerMessage::Rejected { reason } => bail!("{reason}"),
            _ => bail!("unexpected management response from {}", endpoint.display()),
        }
    }

    fn status(&self, endpoint: &SocketPath) -> Result<SessionInfo> {
        Self::decode_status(endpoint, self.request(endpoint, ClientMessage::Status)?)
    }

    fn require_published(endpoint: &SocketPath, info: SessionInfo) -> Result<SessionInfo> {
        ensure!(
            !info.pending,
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

    pub fn entries(&self) -> Result<Vec<SessionInfo>> {
        self.check_cancellation()?;
        let mut entries = Vec::new();
        for endpoint in self.ipc.discover()? {
            self.check_cancellation()?;
            if let Some(info) = self.inspect_existing(&endpoint)?
                && !info.pending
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
                Ok(Some(info)) if !info.pending => info,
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
        let mut args = vec![
            "server".into(),
            STARTUP_NOTIFY_ARG.into(),
            "--workspace".into(),
            workspace.as_os_str().to_owned(),
            "--socket".into(),
            endpoint.as_path().as_os_str().to_owned(),
        ];
        if let Some(config) = config {
            args.extend(["--config".into(), config.as_os_str().to_owned()]);
        }
        if let Some(name) = name {
            args.extend(["--session-name".into(), name.into()]);
        }
        if matches!(lifetime, SessionLifetime::Pending) {
            args.push("--pending-attach".into());
        }
        args.push("--".into());
        args.extend(files.iter().map(|path| path.as_os_str().to_owned()));
        let specification = DaemonSpec {
            program: self
                .host
                .current_exe()
                .map_err(ConnectionError::retryable)?,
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
                    bail!("server startup failed: {reason}; see {}", log.display());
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

    fn start_pending(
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
            if !started.pending {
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
                    ClientMessage::ClaimPendingSession { pid: started.pid },
                )
                .map_err(ConnectionError::retryable)?,
            )
            .map_err(ConnectionError::retryable)?;
            if !claimed.pending || claimed.server_instance != started.server_instance {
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
            self.check_protocol(&info.version)?;
            if info.pending {
                return Err(ConnectionError::retryable(anyhow!(
                    "the workspace session is awaiting its first attach"
                )));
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
        let status = self.request_on(&mut stream, ClientMessage::Status)?;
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

    fn stop_legacy_idle_session(
        &self,
        endpoint: &SocketPath,
        mut guard: Stream,
        info: &SessionInfo,
        process: &dyn ProcessStop,
        version: &VersionInfo,
    ) -> Result<()> {
        let mut stop = self.reconnect_peer(endpoint, process, "replace")?;
        self.handshake_as(&mut stop, version)?;
        self.handshake_as(&mut guard, version)?;
        // Legacy Stop checks for unsaved buffers but permits stopping an attached
        // client. Hold its exclusive attachment until Stop has entered shutdown.
        match self.request_on(
            &mut guard,
            ClientMessage::Attach {
                expected_session: Some(info.session_id.clone()),
                client_id: format!("zess-ssh-replacement-{}", self.host.process_id()),
                width: 80,
                height: 24,
                files: Vec::new(),
                initial_documents: false,
            },
        )? {
            ServerMessage::Attached {
                server_instance, ..
            } if server_instance == info.server_instance => {}
            ServerMessage::Rejected { reason } => bail!("{reason}"),
            _ => bail!("unexpected attachment response from {}", endpoint.display()),
        }
        match self.request_on(&mut stop, ClientMessage::Stop { force: false })? {
            ServerMessage::Exited => {}
            ServerMessage::Rejected { .. } => {
                bail!(
                    "the session has unsaved changes. Save them with a protocol {} client, detach, and retry",
                    version.protocol_version
                )
            }
            _ => bail!("unexpected management response from {}", endpoint.display()),
        }
        drop(guard);
        self.wait_for_stop(process)
    }

    fn force_stop_legacy_session(
        &self,
        endpoint: &SocketPath,
        info: &SessionInfo,
        process: &dyn ProcessStop,
        version: &VersionInfo,
    ) -> Result<()> {
        let status = self.reconnect_peer(endpoint, process, "confirm replacement")?;
        let current = self.status_on(endpoint, status)?;
        ensure!(
            current.session_id == info.session_id
                && current.server_instance == info.server_instance,
            "session {} changed while awaiting confirmation",
            info.session_id.0
        );
        let mut stop = self.reconnect_peer(endpoint, process, "replace")?;
        self.handshake_as(&mut stop, version)?;
        match self.request_on(&mut stop, ClientMessage::Stop { force: true })? {
            ServerMessage::Exited => self.wait_for_stop(process),
            ServerMessage::Rejected { reason } => bail!("{reason}"),
            _ => bail!("unexpected management response from {}", endpoint.display()),
        }
    }

    pub(crate) fn connect_or_replace_selected(
        &self,
        target: &SessionTarget,
        config: Option<&Path>,
        confirm: impl FnOnce(&SessionInfo) -> Result<bool, ConnectionError>,
    ) -> Result<(Stream, SessionInfo, Box<dyn ProcessStop>, Option<u32>), ConnectionError> {
        let (stream, info, process) = self.connect_selected(target)?;
        let local = VersionInfo::new(self.build_id().map_err(ConnectionError::retryable)?);
        let Err(mismatch) = local.check_compatible(&info.version) else {
            return Ok((stream, info, process, None));
        };
        let protocol = info.version.protocol_version;
        let label = info.name.as_deref().unwrap_or(&info.id);
        // Protocol 6 retains the management messages and the exclusive Attach
        // used to guard a non-forced Stop on protocol 4 and 5.
        if !matches!((local.protocol_version, protocol), (6, 4 | 5)) {
            return Err(ConnectionError::from(mismatch).context(format!(
                "Cannot automatically replace session {label}. Use a matching client to attach or stop it on the remote host"
            )));
        }
        let workspace = self
            .filesystem
            .canonicalize(Path::new(&info.workspace))
            .context("open server workspace")
            .map_err(ConnectionError::non_retryable)?;
        let endpoint = target.endpoint();
        let version = VersionInfo {
            protocol_version: protocol,
            build_id: local.build_id,
        };
        let stopped = if info.attached || info.modified {
            drop(stream);
            if !confirm(&info)? {
                return Err(ConnectionError::non_retryable(anyhow!(
                    "Restart of session {label} cancelled"
                )));
            }
            self.force_stop_legacy_session(endpoint, &info, process.as_ref(), &version)
        } else {
            self.stop_legacy_idle_session(endpoint, stream, &info, process.as_ref(), &version)
        };
        stopped
            .with_context(|| format!("Could not replace session {label} using protocol {protocol}"))
            .map_err(ConnectionError::non_retryable)?;
        let replacement = self
            .start_named(&workspace, endpoint, config, &[], info.name.as_deref())
            .with_context(|| format!("Session {label} stopped. Could not start its replacement"))
            .map_err(ConnectionError::non_retryable)?;
        let (stream, replacement, process) =
            self.connect_selected(&SessionTarget::instance(replacement))?;
        self.check_protocol(&replacement.version)?;
        Ok((stream, replacement, process, Some(protocol)))
    }

    fn stop_on(
        &self,
        endpoint: &SocketPath,
        mut stream: Stream,
        process: &dyn ProcessStop,
        force: bool,
    ) -> Result<()> {
        self.check_cancellation()?;
        let response = self
            .handshake(&mut stream)
            .and_then(|()| self.request_on(&mut stream, ClientMessage::Stop { force }));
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
        let (stream, process) = self.connect_with_peer(endpoint)?;
        self.stop_on(endpoint, stream, process.as_ref(), force)
    }

    pub fn stop_target(&self, target: &SessionTarget, force: bool) -> Result<()> {
        let SessionTarget::Instance { endpoint, .. } = target else {
            return self.stop(target.endpoint(), force);
        };
        let (stream, _, process) = self.connect_selected(target)?;
        self.stop_on(endpoint, stream, process.as_ref(), force)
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
        let info = match self.status_on(endpoint, stream) {
            Ok(info) => {
                target.check_identity(&info)?;
                Some(info)
            }
            Err(_)
                if force && workspace.is_some() && matches!(target, SessionTarget::Endpoint(_)) =>
            {
                None
            }
            Err(error) => return Err(error),
        };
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
        let stream = self.reconnect_peer(endpoint, process.as_ref(), "restart")?;
        self.stop_on(endpoint, stream, process.as_ref(), force)?;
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
