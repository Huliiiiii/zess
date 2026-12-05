use std::{
    error::Error,
    ffi::OsString,
    fmt,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, anyhow};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use zess_error::ErrorReport;
use zess_platform::{
    Cancellation, CancellationToken, ConsoleMode, ProcessError, ProcessRunner, ProcessSpec,
};
use zess_protocol::{ClientMessage, ConnectionError, Retriable, ServerMessage, VersionInfo};

use crate::{
    AskpassConfig, ProgressReporter, ProxyFailureRetry, ProxyHandshake, ProxyHello, ProxyOperation,
    ProxyRequest, RemoteProgress, RemoteStage, ServerBootstrap, SessionReplacement,
    SessionReplacementDecision, SshConnection,
    bootstrap::{BootstrapCache, CachedProxyStatus, ProxyMode, launch_proxy},
};

fn configuration_value<'a>(configuration: &'a [u8], prefix: &[u8]) -> Option<&'a [u8]> {
    configuration.split(|byte| *byte == b'\n').find_map(|line| {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        line.strip_prefix(prefix)
    })
}

fn jump_command_args(
    configuration: &[u8],
    config_file: Option<&Path>,
) -> anyhow::Result<Option<Vec<OsString>>> {
    let Some(route) = configuration_value(configuration, b"proxyjump ") else {
        return Ok(None);
    };
    let route = std::str::from_utf8(route)?;
    if route.eq_ignore_ascii_case("none") {
        return Ok(None);
    }
    // OpenSSH inserts these arguments unquoted into the implicit ProxyCommand.
    anyhow::ensure!(
        !route.contains(|ch: char| ch.is_whitespace() || "%'\"\\`$;|&<>()*?~".contains(ch)),
        "ProxyJump requires shell or token expansion"
    );

    // OpenSSH invokes the last jump with the preceding route as its own -J.
    let (preceding, hop) = match route.rsplit_once(',') {
        Some((preceding, hop)) => (Some(preceding), hop),
        None => (None, route),
    };
    let (user, address) = match hop.rsplit_once('@') {
        Some((user, address)) => (Some(user), address),
        None => (None, hop),
    };
    let (host, port) = if let Some(address) = address.strip_prefix('[') {
        let (host, suffix) = address
            .split_once(']')
            .context("invalid ProxyJump address")?;
        let port = if suffix.is_empty() {
            None
        } else {
            Some(suffix.strip_prefix(':').context("invalid ProxyJump port")?)
        };
        (host, port)
    } else {
        match address.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (address, None),
        }
    };
    anyhow::ensure!(
        !host.is_empty() && !host.starts_with('-'),
        "invalid ProxyJump host"
    );

    let destination_host =
        configuration_value(configuration, b"hostname ").context("missing OpenSSH hostname")?;
    let destination_port =
        configuration_value(configuration, b"port ").context("missing OpenSSH port")?;
    let destination = format!(
        "[{}]:{}",
        std::str::from_utf8(destination_host)?,
        std::str::from_utf8(destination_port)?
    );
    let mut args = vec!["-G".into()];
    if let Some(user) = user {
        args.extend(["-l".into(), user.into()]);
    }
    if let Some(port) = port {
        args.extend(["-p".into(), port.into()]);
    }
    if let Some(preceding) = preceding {
        args.extend(["-J".into(), preceding.into()]);
    }
    if let Some(config) = config_file {
        args.extend(["-F".into(), config.into()]);
    }
    args.extend(["-W".into(), destination.into(), "--".into(), host.into()]);
    Ok(Some(args))
}

#[derive(Clone)]
pub struct SshTarget {
    pub host: String,
    pub port: Option<u16>,
    pub user: Option<String>,
    pub identity_file: Option<PathBuf>,
    pub config_file: Option<PathBuf>,
    pub jump_host: Option<String>,
    pub cancellation: Option<CancellationToken>,
    pub progress: Option<Arc<dyn ProgressReporter>>,
    pub askpass: Option<AskpassConfig>,
    pub request_deadline: Option<Instant>,
    pub(crate) bootstrap_cache: Option<PathBuf>,
}

impl SshTarget {
    pub fn new(host: String) -> Self {
        Self {
            host,
            port: None,
            user: None,
            identity_file: None,
            config_file: None,
            jump_host: None,
            cancellation: None,
            progress: None,
            askpass: None,
            request_deadline: None,
            bootstrap_cache: None,
        }
    }

    pub fn with_bootstrap_cache(mut self, cache_dir: PathBuf) -> Self {
        self.bootstrap_cache = Some(cache_dir);
        self
    }

    fn command_for_target(&self) -> Result<ProcessSpec, ConnectionError> {
        if self.host.is_empty()
            || self.host.starts_with('-')
            || self.host.chars().any(char::is_whitespace)
            || self.host.contains('\0')
        {
            return Err(ConnectionError::non_retryable(anyhow!(
                "SSH host must be a host name or SSH config alias"
            )));
        }
        let mut spec = ProcessSpec::new("ssh");
        spec.args(["-T", "-o", "ClearAllForwardings=yes"]);
        if let Some(port) = self.port {
            spec.args([OsString::from("-p"), port.to_string().into()]);
        }
        if let Some(user) = &self.user {
            spec.arg("-l").arg(user);
        }
        if let Some(identity) = &self.identity_file {
            spec.arg("-i").arg(identity);
        }
        if let Some(config) = &self.config_file {
            spec.arg("-F").arg(config);
        }
        if let Some(jump) = &self.jump_host {
            spec.arg("-J").arg(jump);
        }
        if let Some(askpass) = &self.askpass {
            spec.env("SSH_ASKPASS", &askpass.program)
                .env("SSH_ASKPASS_REQUIRE", "force")
                .env("ZESS_SSH_ASKPASS_ENDPOINT", askpass.endpoint.as_path());
            spec.console_mode = ConsoleMode::Hidden;
        } else {
            spec.console_mode = ConsoleMode::Inherit;
        }
        spec.arg("--").arg(&self.host);
        Ok(spec)
    }

    pub fn command(&self, remote_command: &str) -> Result<ProcessSpec, ConnectionError> {
        let mut spec = self.command_for_target()?;
        spec.arg(remote_command);
        Ok(spec)
    }

    pub(crate) fn hash_effective_configuration(
        &self,
        hash: &mut Sha256,
        runner: &dyn ProcessRunner,
    ) -> Result<bool, ConnectionError> {
        let mut spec = self.command_for_target()?;
        spec.args.insert(0, "-G".into());
        spec.console_mode = ConsoleMode::Hidden;
        let deadline = Deadline::new(self);
        let mut visited = Vec::new();
        loop {
            self.check_cancellation()
                .map_err(ConnectionError::non_retryable)?;
            let result = runner.output(&spec, None, &deadline);
            self.check_cancellation()
                .map_err(ConnectionError::non_retryable)?;
            if !visited.is_empty() && deadline.expired() {
                return Ok(false);
            }
            let host = spec
                .args
                .last()
                .expect("the SSH destination is the final argument");
            let host = host.to_string_lossy();
            let output = result.map_err(|error| {
                classify_process_error(error)
                    .context(format!("read effective OpenSSH configuration for {host}"))
            })?;
            if !output.status.success() {
                return Err(ConnectionError::non_retryable(anyhow!(
                    "OpenSSH configuration for {host} failed ({}): {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                )));
            }
            if output.stdout.is_empty() {
                return Err(ConnectionError::non_retryable(anyhow!(
                    "OpenSSH returned no configuration for {host}"
                )));
            }

            let configuration = Sha256::digest(&output.stdout);
            if visited.contains(&configuration) {
                return Err(ConnectionError::non_retryable(anyhow!(
                    "OpenSSH ProxyJump route loops through {host}"
                )));
            }
            hash.update(configuration);
            // OpenSSH can still connect when its implicit command requires shell expansion.
            let Ok(next) = jump_command_args(&output.stdout, self.config_file.as_deref()) else {
                return Ok(false);
            };
            let Some(next) = next else {
                return Ok(true);
            };
            visited.push(configuration);
            spec.args = next;
        }
    }

    pub(crate) fn report(&self, event: RemoteProgress) {
        if let Some(progress) = &self.progress {
            progress.report(event);
        }
    }

    pub(crate) fn check_cancellation(&self) -> anyhow::Result<()> {
        if let Some(cancellation) = &self.cancellation {
            cancellation.check()?;
        }
        Ok(())
    }
}

impl Cancellation for SshTarget {
    fn check(&self) -> anyhow::Result<()> {
        self.check_cancellation()
    }
}

pub(crate) fn classify_process_error(error: ProcessError) -> ConnectionError {
    let kind = error.command_start_kind();
    let cause = error.into_cause();
    if matches!(
        kind,
        Some(
            io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied | io::ErrorKind::InvalidInput
        )
    ) {
        ConnectionError::non_retryable(cause)
    } else {
        ConnectionError::retryable(cause)
    }
}

pub trait Connector {
    type Connection;
    fn connect(&mut self) -> Result<Self::Connection, ConnectionError>;
}

#[derive(Debug)]
struct ProxyRejected {
    error: ErrorReport,
    retry: ProxyFailureRetry,
}

impl fmt::Display for ProxyRejected {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "remote proxy: {}", self.error)
    }
}

impl Error for ProxyRejected {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.error.source()
    }
}

impl Retriable for ProxyRejected {
    fn is_retriable(&self) -> bool {
        self.retry.is_retriable()
    }
}

pub struct SshConnector<R> {
    pub target: SshTarget,
    pub bootstrap: Arc<dyn ServerBootstrap>,
    pub runner: R,
    pub request: ProxyRequest,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CachedProxyHello {
    Hello(ProxyHello),
    Status(CachedProxyStatus),
}

impl<R: ProcessRunner> SshConnector<R> {
    fn start_proxy(
        &self,
        command: &str,
        version: &VersionInfo,
    ) -> Result<SshConnection, ConnectionError> {
        self.target
            .report(RemoteProgress::Stage(RemoteStage::Connecting));
        let spec = self.target.command(command)?;
        let mut connection = SshConnection::with_cancellation(
            self.runner.spawn(&spec).map_err(classify_process_error)?,
            self.target.cancellation.clone(),
            self.target.progress.clone(),
        )
        .map_err(ConnectionError::retryable)?;
        write_initial_request(
            &mut connection,
            &ClientMessage::Hello {
                version: version.clone(),
            },
            &self.target,
        )?;
        Ok(connection)
    }

    fn try_connect(
        &self,
        cache: Option<&BootstrapCache>,
        confirm: impl FnOnce(&SessionReplacement) -> Result<bool, ConnectionError>,
    ) -> Result<SshConnection, ConnectionError> {
        self.target
            .check_cancellation()
            .map_err(ConnectionError::non_retryable)?;
        let version = VersionInfo::new(zess_build::version());
        let (plan, (mut connection, hello)) = launch_proxy(
            &self.target,
            self.bootstrap.as_ref(),
            &self.runner,
            ProxyMode::Single,
            cache,
            |command| {
                let mut connection = self.start_proxy(command, &version)?;
                match read_initial(&mut connection, &self.target)? {
                    CachedProxyHello::Hello(hello) => Ok(Some((connection, hello))),
                    CachedProxyHello::Status(CachedProxyStatus::StaleBootstrap) => Ok(None),
                }
            },
        )?;
        let (ready, peer) = complete_proxy_handshake(
            &mut connection,
            &self.target,
            &self.request,
            &version,
            hello,
            confirm,
        )?;
        connection.session_id = ready.session_id;
        connection.replaced_protocol = ready.replaced_protocol;
        connection
            .set_nonblocking(false)
            .map_err(ConnectionError::retryable)?;
        self.target
            .check_cancellation()
            .map_err(ConnectionError::non_retryable)?;
        connection
            .release_console()
            .map_err(ConnectionError::retryable)?;
        plan.remember(cache, peer, None);
        self.target
            .report(RemoteProgress::Stage(RemoteStage::Ready));
        Ok(connection)
    }

    pub fn connect_with_replacement_confirmation(
        &mut self,
        confirm: impl FnOnce(&SessionReplacement) -> Result<bool, ConnectionError>,
    ) -> Result<SshConnection, ConnectionError> {
        let cache = BootstrapCache::new(&self.target, &self.runner)?;
        let result = self.try_connect(cache.as_ref(), confirm);
        if result.is_err()
            && let Some(cache) = cache
        {
            cache.remove();
        }
        result
    }
}

impl<R: ProcessRunner> Connector for SshConnector<R> {
    type Connection = SshConnection;

    fn connect(&mut self) -> Result<Self::Connection, ConnectionError> {
        self.connect_with_replacement_confirmation(|_| Ok(false))
    }
}

fn write_initial_request(
    connection: &mut impl ProxyIo,
    request: &impl Serialize,
    target: &SshTarget,
) -> Result<(), ConnectionError> {
    let deadline = Deadline::new(target);
    let bytes = zess_ipc::framing::encode(request).map_err(ConnectionError::non_retryable)?;
    if bytes.len() > 1024 * 1024 {
        return Err(ConnectionError::non_retryable(anyhow!(
            "remote proxy request exceeds limit"
        )));
    }
    connection
        .set_nonblocking(true)
        .map_err(ConnectionError::retryable)?;
    let mut written = 0;
    while written < bytes.len() {
        deadline.check().map_err(ConnectionError::retryable)?;
        match connection.write(&bytes[written..]) {
            Ok(0) => {
                return Err(ConnectionError::retryable(anyhow!(
                    "remote proxy closed before receiving its initial request"
                )));
            }
            Ok(size) => written += size,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10))
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                return Err(ConnectionError::retryable(error).context("send remote proxy request"));
            }
        }
    }
    loop {
        deadline.check().map_err(ConnectionError::retryable)?;
        match connection.flush() {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10))
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                return Err(ConnectionError::retryable(error).context("flush remote proxy request"));
            }
        }
    }
}

fn read_initial<T: DeserializeOwned>(
    connection: &mut impl ProxyIo,
    target: &SshTarget,
) -> Result<T, ConnectionError> {
    connection
        .set_nonblocking(true)
        .map_err(ConnectionError::retryable)?;
    let deadline = Deadline::new(target);
    let mut bytes = Vec::new();
    loop {
        deadline.check().map_err(ConnectionError::retryable)?;
        let mut byte = [0];
        match connection.read(&mut byte) {
            Ok(0) => {
                return Err(ConnectionError::retryable(anyhow!(
                    "remote proxy closed during handshake"
                )));
            }
            Ok(_) => {
                bytes.push(byte[0]);
                if bytes.len() > 1024 * 1024 {
                    return Err(ConnectionError::non_retryable(anyhow!(
                        "remote proxy handshake exceeds limit"
                    )));
                }
                if byte[0] == b'\n' {
                    break;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                return Err(ConnectionError::retryable(error)
                    .context("wait for remote proxy authentication and readiness"));
            }
        }
    }
    serde_json::from_slice(&bytes)
        .context("decode remote proxy handshake")
        .map_err(ConnectionError::non_retryable)
}

trait ProxyIo: Read + Write {
    fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()>;
}

impl ProxyIo for SshConnection {
    fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        SshConnection::set_nonblocking(self, nonblocking)
    }
}

impl ProxyIo for zess_ipc::Stream {
    fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        zess_ipc::Stream::set_nonblocking(self, nonblocking)
    }
}

pub struct ProxyReady {
    pub session_id: Option<String>,
    pub replaced_protocol: Option<u32>,
}

fn complete_proxy_handshake(
    connection: &mut impl ProxyIo,
    target: &SshTarget,
    request: &ProxyRequest,
    version: &VersionInfo,
    hello: ProxyHello,
    confirm: impl FnOnce(&SessionReplacement) -> Result<bool, ConnectionError>,
) -> Result<(ProxyReady, VersionInfo), ConnectionError> {
    let ProxyHello {
        message: ServerMessage::Hello { version: peer },
        create_and_attach,
    } = hello
    else {
        return Err(ConnectionError::non_retryable(anyhow!(
            "remote proxy did not send hello"
        )));
    };
    version.check_compatible(&peer).map_err(|error| {
        ConnectionError::new(error)
            .context("Use a Zess build with a matching protocol version on the remote host")
    })?;
    if matches!(&request.operation, ProxyOperation::CreateAndAttach { .. }) && !create_and_attach {
        return Err(ConnectionError::non_retryable(anyhow!(
            "The remote Zess does not support --new. Update Zess on the SSH host and retry"
        )));
    }
    write_initial_request(connection, request, target)?;
    let handshake = match read_initial(connection, target)? {
        ProxyHandshake::ConfirmReplacement { session } => {
            let decision = if confirm(&session)? {
                SessionReplacementDecision::Replace {
                    session_id: session.session_id,
                }
            } else {
                SessionReplacementDecision::Cancel
            };
            target
                .check_cancellation()
                .map_err(ConnectionError::non_retryable)?;
            write_initial_request(connection, &decision, target)?;
            read_initial(connection, target)?
        }
        handshake => handshake,
    };
    match handshake {
        ProxyHandshake::Ready {
            session_id,
            replaced_protocol,
        } => {
            return Ok((
                ProxyReady {
                    session_id,
                    replaced_protocol,
                },
                peer,
            ));
        }
        ProxyHandshake::Failed { error, retry } => {
            return Err(ConnectionError::new(ProxyRejected { error, retry }));
        }
        ProxyHandshake::ConfirmReplacement { .. } => {
            return Err(ConnectionError::non_retryable(anyhow!(
                "remote proxy repeated the session replacement confirmation"
            )));
        }
    }
}

pub fn handshake_proxy(
    connection: &mut zess_ipc::Stream,
    target: &SshTarget,
    request: &ProxyRequest,
    confirm: impl FnOnce(&SessionReplacement) -> Result<bool, ConnectionError>,
) -> Result<ProxyReady, ConnectionError> {
    let version = VersionInfo::new(zess_build::version());
    write_initial_request(
        connection,
        &ClientMessage::Hello {
            version: version.clone(),
        },
        target,
    )?;
    let hello = read_initial(connection, target)?;
    let (ready, _) =
        complete_proxy_handshake(connection, target, request, &version, hello, confirm)?;
    connection
        .set_nonblocking(false)
        .map_err(ConnectionError::retryable)?;
    target
        .check_cancellation()
        .map_err(ConnectionError::non_retryable)?;
    target.report(RemoteProgress::Stage(RemoteStage::Ready));
    Ok(ready)
}

pub(crate) struct Deadline<'a> {
    expires: Instant,
    cancellation: Option<&'a CancellationToken>,
}

impl<'a> Deadline<'a> {
    pub(crate) fn new(target: &'a SshTarget) -> Self {
        let default = Instant::now() + Duration::from_secs(120);
        Self {
            expires: target.request_deadline.unwrap_or(default).min(default),
            cancellation: target.cancellation.as_ref(),
        }
    }

    fn expired(&self) -> bool {
        Instant::now() >= self.expires
    }
}

impl Cancellation for Deadline<'_> {
    fn check(&self) -> anyhow::Result<()> {
        if let Some(cancellation) = self.cancellation {
            cancellation.check()?;
        }
        anyhow::ensure!(!self.expired(), "SSH connection timed out");
        Ok(())
    }
}
