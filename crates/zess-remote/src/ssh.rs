use std::{
    ffi::OsString,
    fmt,
    io::{self, Read, Write},
    path::PathBuf,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, anyhow};
use serde::{Serialize, de::DeserializeOwned};
use zess_platform::{
    Cancellation, CancellationToken, ConsoleMode, ProcessError, ProcessRunner, ProcessSpec,
};
use zess_protocol::{ClientMessage, ConnectionError, Retriable, ServerMessage, VersionInfo};

use crate::{
    AskpassConfig, ProgressReporter, ProxyFailureRetry, ProxyHandshake, ProxyHello, ProxyOperation,
    ProxyRequest, RemoteProgress, RemoteStage, ServerBootstrap, SessionReplacement,
    SessionReplacementDecision, SshConnection,
};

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
        }
    }

    pub fn command(&self, remote_command: &str) -> Result<ProcessSpec, ConnectionError> {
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
        spec.arg("--").arg(&self.host).arg(remote_command);
        Ok(spec)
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
    message: String,
    retry: ProxyFailureRetry,
}

impl fmt::Display for ProxyRejected {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "remote proxy: {}", self.message)
    }
}

impl std::error::Error for ProxyRejected {}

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

impl<R: ProcessRunner> SshConnector<R> {
    pub fn connect_with_replacement_confirmation(
        &mut self,
        confirm: impl FnOnce(&SessionReplacement) -> Result<bool, ConnectionError>,
    ) -> Result<SshConnection, ConnectionError> {
        self.target
            .check_cancellation()
            .map_err(ConnectionError::non_retryable)?;
        let command = self.bootstrap.prepare(&self.target, &self.runner)?;
        self.target
            .report(RemoteProgress::Stage(RemoteStage::Connecting));
        let spec = self.target.command(&command)?;
        let mut connection = SshConnection::with_cancellation(
            self.runner.spawn(&spec).map_err(classify_process_error)?,
            self.target.cancellation.clone(),
            self.target.progress.clone(),
        )
        .map_err(ConnectionError::retryable)?;
        let version = VersionInfo::new(zess_build::version());
        write_initial_request(
            &mut connection,
            &ClientMessage::Hello {
                version: version.clone(),
            },
            &self.target,
        )?;
        let ProxyHello {
            message: ServerMessage::Hello { version: peer },
            create_and_attach,
        } = read_initial(&mut connection, &self.target)?
        else {
            return Err(ConnectionError::non_retryable(anyhow!(
                "remote proxy did not send hello"
            )));
        };
        version.check_compatible(&peer).map_err(|error| {
            ConnectionError::new(error)
                .context("Use a Zess build with a matching protocol version on the remote host")
        })?;
        if matches!(
            &self.request.operation,
            ProxyOperation::CreateAndAttach { .. }
        ) && !create_and_attach
        {
            return Err(ConnectionError::non_retryable(anyhow!(
                "The remote Zess does not support --new. Update Zess on the SSH host and retry"
            )));
        }
        write_initial_request(&mut connection, &self.request, &self.target)?;
        let handshake = match read_initial(&mut connection, &self.target)? {
            ProxyHandshake::ConfirmReplacement { session } => {
                let decision = if confirm(&session)? {
                    SessionReplacementDecision::Replace {
                        session_id: session.session_id,
                    }
                } else {
                    SessionReplacementDecision::Cancel
                };
                self.target
                    .check_cancellation()
                    .map_err(ConnectionError::non_retryable)?;
                write_initial_request(&mut connection, &decision, &self.target)?;
                read_initial(&mut connection, &self.target)?
            }
            handshake => handshake,
        };
        match handshake {
            ProxyHandshake::Ready {
                session_id,
                replaced_protocol,
            } => {
                connection.session_id = session_id;
                connection.replaced_protocol = replaced_protocol;
            }
            ProxyHandshake::Failed { message, retry } => {
                return Err(ConnectionError::new(ProxyRejected { message, retry }));
            }
            ProxyHandshake::ConfirmReplacement { .. } => {
                return Err(ConnectionError::non_retryable(anyhow!(
                    "remote proxy repeated the session replacement confirmation"
                )));
            }
        }
        connection
            .set_nonblocking(false)
            .map_err(ConnectionError::retryable)?;
        self.target
            .check_cancellation()
            .map_err(ConnectionError::non_retryable)?;
        connection
            .release_console()
            .map_err(ConnectionError::retryable)?;
        self.target
            .report(RemoteProgress::Stage(RemoteStage::Ready));
        Ok(connection)
    }
}

impl<R: ProcessRunner> Connector for SshConnector<R> {
    type Connection = SshConnection;

    fn connect(&mut self) -> Result<Self::Connection, ConnectionError> {
        self.connect_with_replacement_confirmation(|_| Ok(false))
    }
}

fn write_initial_request(
    connection: &mut SshConnection,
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
                thread::sleep(Duration::from_millis(10));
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
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                return Err(ConnectionError::retryable(error).context("flush remote proxy request"));
            }
        }
    }
}

fn read_initial<T: DeserializeOwned>(
    connection: &mut SshConnection,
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

pub(crate) struct Deadline<'a> {
    expires: Instant,
    cancellation: Option<&'a CancellationToken>,
}

impl<'a> Deadline<'a> {
    pub(crate) fn new(target: &'a SshTarget) -> Self {
        Self {
            expires: Instant::now() + Duration::from_secs(120),
            cancellation: target.cancellation.as_ref(),
        }
    }
}

impl Cancellation for Deadline<'_> {
    fn check(&self) -> anyhow::Result<()> {
        if let Some(cancellation) = self.cancellation {
            cancellation.check()?;
        }
        anyhow::ensure!(Instant::now() < self.expires, "SSH connection timed out");
        Ok(())
    }
}
