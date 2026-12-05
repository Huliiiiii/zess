use std::{
    ffi::{OsStr, OsString},
    fs::OpenOptions,
    io::{self, BufRead, BufReader, IsTerminal, Read, Write},
    net::Shutdown,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use zess_error::{ErrorReport, SharedError};
use zess_ipc::{
    LocalIpc, NativeLocalIpc, SocketPath, Stream, framing,
    platform::{DaemonControl, DaemonHandle, DaemonSpec, NativeDaemonControl, ProcessWait},
};
use zess_platform::{
    Cancellation, CancellationToken, ConsoleMode, ProcessRunner, ProcessSpec, SystemProcessRunner,
};
use zess_protocol::{ConnectionError, Retriable};
use zess_remote::{
    AskpassBroker, AskpassConfig, MuxStream, ProgressReporter, RemoteProgress, SshMux, SshPrompt,
    SshPromptHandler, SshPromptKind, SshTarget, ssh_transport_profile,
};

use super::RemoteOptions;

#[cfg(test)]
mod tests;

pub const COMMAND: &str = "ssh-transport";
const CONNECT_INTERVAL: Duration = Duration::from_millis(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const ACCEPT_INTERVAL: Duration = Duration::from_millis(250);
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const CONTROL_LIMIT: usize = 64 * 1024;

#[derive(Deserialize, Serialize)]
struct OpenStream {
    profile: String,
    askpass: PathBuf,
}

#[derive(Deserialize, Serialize)]
enum Request {
    Open(OpenStream),
    OpenExisting { profile: String },
    CloseIfIdle { instance: u32 },
}

#[derive(Deserialize, Serialize)]
enum OpenReply {
    Reserved,
    Progress(RemoteProgress),
    Opened {
        instance: u32,
    },
    Draining,
    Failed {
        #[serde(flatten)]
        error: ErrorReport,
        retryable: bool,
    },
}

#[derive(Deserialize, Serialize)]
enum CloseReply {
    Closing,
    Busy,
    DifferentInstance,
}

pub(super) struct TransportProcess {
    ipc: Arc<dyn LocalIpc>,
    endpoint: SocketPath,
    profile: String,
    instance: u32,
    peer: Result<Box<dyn ProcessWait>, SharedError>,
}

impl TransportProcess {
    pub(super) fn existing(&self) -> ExistingTransport {
        ExistingTransport {
            ipc: self.ipc.clone(),
            endpoint: self.endpoint.clone(),
            profile: self.profile.clone(),
        }
    }

    pub(super) fn close_if_idle(&self, deadline: Instant) -> Result<()> {
        let peer = self.peer.as_ref().map_err(Clone::clone)?;
        if peer.wait(Duration::ZERO)? {
            return Ok(());
        }

        let reply = (|| -> Result<CloseReply> {
            let mut local = self.ipc.connect(&self.endpoint)?;
            // Recheck on the connected socket before sending the instance PID.
            // While the original process lives, a replacement cannot have this PID.
            if peer.wait(Duration::ZERO)? {
                return Ok(CloseReply::Closing);
            }
            let remaining = || -> Result<Duration> {
                let remaining = deadline.saturating_duration_since(Instant::now());
                ensure!(
                    !remaining.is_zero(),
                    "timed out contacting local SSH transport"
                );
                Ok(remaining)
            };
            local.set_write_timeout(Some(remaining()?))?;
            framing::write(
                &mut local,
                &Request::CloseIfIdle {
                    instance: self.instance,
                },
            )?;
            local.set_read_timeout(Some(remaining()?))?;
            read_control(&mut BufReader::new(local))?
                .context("local SSH transport closed before replying")
        })();
        if matches!(reply, Ok(CloseReply::Busy)) {
            return Ok(());
        }
        if peer.wait(deadline.saturating_duration_since(Instant::now()))? {
            return Ok(());
        }
        match reply? {
            CloseReply::Closing => bail!("local SSH transport did not exit before the deadline"),
            CloseReply::DifferentInstance => {
                bail!("the original local SSH transport is still running")
            }
            CloseReply::Busy => unreachable!(),
        }
    }
}

pub(super) struct Channel {
    pub stream: Stream,
    pub transport: TransportProcess,
}

fn profile_endpoint(profile: &str) -> Result<SocketPath> {
    ensure!(
        profile.len() == 64 && profile.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid SSH transport profile"
    );
    SocketPath::for_ssh_transport(&format!("v2-{}", &profile[..29]))
}

pub(super) struct ExistingTransport {
    ipc: Arc<dyn LocalIpc>,
    endpoint: SocketPath,
    profile: String,
}

impl ExistingTransport {
    pub(super) fn for_target(
        target: &SshTarget,
        ipc: Arc<dyn LocalIpc>,
        program: &Path,
    ) -> Result<Self, ConnectionError> {
        let profile = ssh_transport_profile(target, program, &SystemProcessRunner)?;
        let endpoint = profile_endpoint(&profile).map_err(ConnectionError::non_retryable)?;
        Ok(Self {
            ipc,
            endpoint,
            profile,
        })
    }

    pub(super) fn open(self, target: &SshTarget) -> Result<Stream, ConnectionError> {
        let local = self
            .ipc
            .connect(&self.endpoint)
            .map_err(ConnectionError::retryable)?;
        let request = Request::OpenExisting {
            profile: self.profile,
        };
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let deadline = target.request_deadline.unwrap_or(deadline).min(deadline);
        let opened = open_channel(local, &request, target, deadline)?;
        opened.map(|opened| opened.stream).ok_or_else(|| {
            ConnectionError::retryable(anyhow!("the SSH transport is no longer available"))
        })
    }
}

fn daemon_spec(
    target: &SshTarget,
    program: &Path,
    profile: &str,
    endpoint: &SocketPath,
) -> DaemonSpec {
    let mut args = vec![COMMAND.into(), profile.into(), target.host.clone().into()];
    if let Some(port) = target.port {
        args.extend([OsString::from("--ssh-port"), port.to_string().into()]);
    }
    if let Some(user) = &target.user {
        args.extend([OsString::from("--ssh-user"), user.into()]);
    }
    if let Some(identity) = &target.identity_file {
        args.extend([OsString::from("--ssh-identity"), identity.into()]);
    }
    if let Some(config) = &target.config_file {
        args.extend([OsString::from("--ssh-config"), config.into()]);
    }
    if let Some(jump) = &target.jump_host {
        args.extend([OsString::from("--ssh-jump"), jump.into()]);
    }
    DaemonSpec {
        program: program.to_path_buf(),
        args,
        cwd: None,
        log_path: endpoint.log_path(),
        notify_startup: false,
    }
}

fn connection_missing(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused | io::ErrorKind::TimedOut
    )
}

fn connection_lost(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::UnexpectedEof
    )
}

fn connect_local(
    ipc: &dyn LocalIpc,
    endpoint: &SocketPath,
    spec: &DaemonSpec,
    target: &SshTarget,
    deadline: Instant,
) -> Result<Stream, ConnectionError> {
    let mut candidate: Option<DaemonHandle> = None;
    let mut next_spawn = Instant::now();
    let result = (|| {
        loop {
            target.check_cancelled()?;
            match ipc.connect(endpoint) {
                Ok(stream) => return Ok(stream),
                Err(error) if connection_missing(&error) && Instant::now() < deadline => {
                    if let Some(child) = &mut candidate
                        && child
                            .try_wait()
                            .map_err(ConnectionError::retryable)?
                            .is_some()
                    {
                        candidate = None;
                    }
                    // A launcher can exit while a draining transport still owns the lock.
                    if candidate.is_none() && Instant::now() >= next_spawn {
                        candidate = Some(
                            NativeDaemonControl
                                .spawn(spec)
                                .map_err(ConnectionError::retryable)?,
                        );
                        next_spawn = Instant::now() + ACCEPT_INTERVAL;
                    }
                    thread::sleep(
                        CONNECT_INTERVAL.min(deadline.saturating_duration_since(Instant::now())),
                    );
                }
                Err(error) => {
                    return Err(ConnectionError::retryable(error).context(format!(
                        "connect to local SSH transport. See {}",
                        spec.log_path.display()
                    )));
                }
            }
        }
    })();
    let reaped = candidate.map(DaemonHandle::reap).transpose();
    let stream = result?;
    reaped.map_err(ConnectionError::retryable)?;
    Ok(stream)
}

fn read_control<T: serde::de::DeserializeOwned>(reader: &mut impl BufRead) -> Result<Option<T>> {
    framing::read(reader, CONTROL_LIMIT)?
        .map(|bytes| framing::decode(&bytes).context("decode local SSH transport message"))
        .transpose()
}

trait CheckCancelled {
    fn check_cancelled(&self) -> Result<(), ConnectionError>;
}

impl CheckCancelled for SshTarget {
    fn check_cancelled(&self) -> Result<(), ConnectionError> {
        self.check().map_err(ConnectionError::non_retryable)
    }
}

struct CancellableInput<'a> {
    local: &'a mut Stream,
    target: &'a SshTarget,
    deadline: Option<Instant>,
}

impl Read for CancellableInput<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        loop {
            self.target.check().map_err(io::Error::other)?;
            if self
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match self.local.read(bytes) {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::Interrupted
                            | io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                    ) => {}
                result => return result,
            }
        }
    }
}

struct ConsolePrompt;

impl SshPromptHandler for ConsolePrompt {
    fn authenticate(
        &self,
        prompt: SshPrompt,
        cancellation: &dyn Cancellation,
    ) -> Result<Option<String>> {
        let askpass = std::env::var_os("SSH_ASKPASS");
        let preference = std::env::var("SSH_ASKPASS_REQUIRE").unwrap_or_default();
        let can_prompt = io::stderr().is_terminal();
        if let Some(askpass) = askpass
            && (preference == "force"
                || preference == "prefer"
                || (!can_prompt
                    && preference != "never"
                    && (std::env::var_os("DISPLAY").is_some()
                        || std::env::var_os("WAYLAND_DISPLAY").is_some())))
        {
            cancellation.check()?;
            let hint = match prompt.kind {
                SshPromptKind::Confirmation => "confirm",
                SshPromptKind::Information => "none",
                SshPromptKind::Secret | SshPromptKind::Visible => "",
            };
            let mut spec = ProcessSpec::new(askpass);
            spec.arg(&prompt.message).env("SSH_ASKPASS_PROMPT", hint);
            spec.console_mode = ConsoleMode::Hidden;
            spec.output_limit = Some(CONTROL_LIMIT);
            let answer = SystemProcessRunner
                .output(&spec, None, cancellation)
                .map_err(zess_platform::ProcessError::into_cause)?;
            if !answer.status.success() {
                return Ok(None);
            }
            if matches!(prompt.kind, SshPromptKind::Confirmation) {
                return Ok(Some("yes".to_owned()));
            }
            let answer = String::from_utf8(answer.stdout)?;
            return Ok(Some(
                answer
                    .split_once('\n')
                    .map_or(answer.as_str(), |(line, _)| line)
                    .trim_end_matches('\r')
                    .to_owned(),
            ));
        }

        if !can_prompt {
            eprintln!("{}", prompt.message);
            return Ok(None);
        }

        use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
        use crossterm::terminal::{disable_raw_mode, enable_raw_mode};

        struct RawMode;
        impl Drop for RawMode {
            fn drop(&mut self) {
                let _ = disable_raw_mode();
                eprintln!();
            }
        }

        eprint!("{}", prompt.message);
        io::stderr().flush()?;
        if matches!(prompt.kind, SshPromptKind::Information) {
            eprintln!();
            return Ok(Some(String::new()));
        }

        enable_raw_mode()?;
        let _raw_mode = RawMode;
        let mut answer = String::new();
        loop {
            cancellation.check()?;
            if !event::poll(Duration::from_millis(25))? {
                continue;
            }
            let Event::Key(key) = event::read()? else {
                continue;
            };
            if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
                continue;
            }
            match key.code {
                KeyCode::Esc => return Ok(None),
                KeyCode::Char('c' | 'd') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Ok(None);
                }
                KeyCode::Enter => return Ok(Some(answer)),
                KeyCode::Backspace if answer.pop().is_some() => {
                    if !matches!(prompt.kind, SshPromptKind::Secret) {
                        eprint!("\x08 \x08");
                    }
                }
                KeyCode::Char(ch) if !ch.is_control() => {
                    answer.push(ch);
                    if !matches!(prompt.kind, SshPromptKind::Secret) {
                        eprint!("{ch}");
                    }
                }
                _ => {}
            }
            io::stderr().flush()?;
        }
    }
}

struct Opened {
    stream: Stream,
    instance: u32,
    peer: Result<Box<dyn ProcessWait>, SharedError>,
}

fn open_channel(
    mut local: Stream,
    request: &Request,
    target: &SshTarget,
    deadline: Instant,
) -> Result<Option<Opened>, ConnectionError> {
    // A reply to Open also proves that this socket's peer was alive when watched.
    let peer = NativeDaemonControl.watch(&local).map_err(SharedError::from);
    local
        .set_read_timeout(Some(CONNECT_INTERVAL))
        .map_err(ConnectionError::retryable)?;
    local
        .set_write_timeout(Some(CONNECT_TIMEOUT))
        .map_err(ConnectionError::retryable)?;
    if let Err(error) = framing::write(&mut local, request) {
        if error.downcast_ref().is_some_and(connection_lost) {
            return Ok(None);
        }
        return Err(ConnectionError::retryable(error));
    }

    let mut reader = BufReader::new(CancellableInput {
        local: &mut local,
        target,
        deadline: Some(deadline),
    });
    loop {
        let reply = match read_control(&mut reader) {
            Ok(None) if reader.get_ref().deadline.is_some() => return Ok(None),
            Err(error)
                if reader.get_ref().deadline.is_some()
                    && error.downcast_ref().is_some_and(connection_lost) =>
            {
                return Ok(None);
            }
            result => result
                .and_then(|reply| reply.context("local SSH transport closed"))
                .map_err(ConnectionError::retryable)?,
        };
        match reply {
            OpenReply::Reserved if matches!(request, Request::Open(_)) => {
                reader.get_mut().deadline = None;
            }
            OpenReply::Reserved => {}
            OpenReply::Progress(event) => {
                if let Some(progress) = &target.progress {
                    progress.report(event);
                } else if let RemoteProgress::Diagnostic(message) = event {
                    eprint!("{message}");
                }
            }
            OpenReply::Opened { instance } => {
                target.check_cancelled()?;
                local
                    .set_read_timeout(None)
                    .map_err(ConnectionError::retryable)?;
                local
                    .set_write_timeout(None)
                    .map_err(ConnectionError::retryable)?;
                return Ok(Some(Opened {
                    stream: local,
                    instance,
                    peer,
                }));
            }
            OpenReply::Draining => return Ok(None),
            OpenReply::Failed { error, retryable } => {
                return Err(if retryable {
                    ConnectionError::retryable(error)
                } else {
                    ConnectionError::non_retryable(error)
                });
            }
        }
    }
}

pub(super) fn open(
    options: &RemoteOptions,
    ipc: Arc<dyn LocalIpc>,
    program: &Path,
) -> Result<Channel, ConnectionError> {
    let target = &options.target;
    target.check_cancelled()?;
    let profile = ssh_transport_profile(target, program, &SystemProcessRunner)?;
    let endpoint = profile_endpoint(&profile).map_err(ConnectionError::non_retryable)?;
    let spec = daemon_spec(target, program, &profile, &endpoint);
    let broker;
    let askpass = if let Some(askpass) = &target.askpass {
        askpass
    } else {
        broker = AskpassBroker::start(
            ipc.clone(),
            program.to_path_buf(),
            target.cancellation.clone().unwrap_or_default(),
            Arc::new(ConsolePrompt),
        )
        .map_err(ConnectionError::retryable)?;
        broker.config()
    };
    let request = Request::Open(OpenStream {
        profile: profile.clone(),
        askpass: askpass.endpoint.as_path().to_path_buf(),
    });
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    loop {
        let local = connect_local(ipc.as_ref(), &endpoint, &spec, target, deadline)?;
        if let Some(Opened {
            stream,
            instance,
            peer,
        }) = open_channel(local, &request, target, deadline)?
        {
            return Ok(Channel {
                stream,
                transport: TransportProcess {
                    ipc,
                    endpoint,
                    profile,
                    instance,
                    peer,
                },
            });
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ConnectionError::retryable(anyhow!(
                "local SSH transport did not accept a channel before the deadline. See {}",
                spec.log_path.display()
            )));
        }
        thread::sleep(CONNECT_INTERVAL.min(remaining));
    }
}

pub(super) fn read_response<T: serde::de::DeserializeOwned>(
    local: &mut Stream,
    target: &SshTarget,
) -> Result<T, ConnectionError> {
    local
        .set_read_timeout(Some(CONNECT_INTERVAL))
        .map_err(ConnectionError::retryable)?;
    let mut reader = BufReader::new(CancellableInput {
        local,
        target,
        deadline: target.request_deadline,
    });
    let response = zess_remote::read_request(&mut reader);
    target.check_cancelled()?;
    response
        .context("read remote management response")
        .map_err(ConnectionError::retryable)
}

struct StartupProgress(Mutex<Option<Stream>>);

impl ProgressReporter for StartupProgress {
    fn report(&self, event: RemoteProgress) {
        let mut local = self.0.lock().unwrap();
        if let Some(stream) = local.as_mut()
            && framing::write(stream, &OpenReply::Progress(event)).is_err()
        {
            let _ = stream.shutdown(Shutdown::Both);
            local.take();
        }
    }
}

fn start_mux(
    mut local: Stream,
    options: &RemoteOptions,
    program: &Path,
    request: OpenStream,
) -> Result<SshMux, ConnectionError> {
    let progress = Arc::new(StartupProgress(Mutex::new(Some(
        local.try_clone().map_err(ConnectionError::retryable)?,
    ))));
    let mut target = options.target.clone();
    target.askpass = Some(AskpassConfig {
        program: program.to_path_buf(),
        endpoint: SocketPath::private(request.askpass),
    });
    target.progress = Some(progress.clone());
    let cancellation = CancellationToken::new();
    let completed = CancellationToken::new();
    target.cancellation = Some(cancellation.clone());
    local
        .set_read_timeout(Some(CONNECT_INTERVAL))
        .map_err(ConnectionError::retryable)?;
    let monitor = thread::Builder::new()
        .name("zess-ssh-startup-monitor".into())
        .spawn({
            let completed = completed.clone();
            let cancellation = cancellation.clone();
            move || {
                while completed.check().is_ok() {
                    match local.read(&mut [0; 1]) {
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::Interrupted
                                    | io::ErrorKind::WouldBlock
                                    | io::ErrorKind::TimedOut
                            ) => {}
                        _ => {
                            cancellation.cancel();
                            break;
                        }
                    }
                }
                let _ = local.set_read_timeout(None);
            }
        })
        .map_err(ConnectionError::retryable)?;
    let transport = SshMux::connect(&target, options.bootstrap.as_ref(), &SystemProcessRunner);
    completed.cancel();
    let _ = monitor.join();
    progress.0.lock().unwrap().take();
    cancellation
        .check()
        .map_err(ConnectionError::non_retryable)?;
    transport
}

enum Lifecycle {
    Accepting { channels: usize },
    Draining,
}

impl Lifecycle {
    fn close_if_idle(&mut self) -> CloseReply {
        match self {
            Self::Accepting { channels: 0 } | Self::Draining => {
                *self = Self::Draining;
                CloseReply::Closing
            }
            Self::Accepting { .. } => CloseReply::Busy,
        }
    }
}

struct ChannelLease<'a>(Option<&'a Mutex<Lifecycle>>);

impl<'a> ChannelLease<'a> {
    fn reserve(lifecycle: &'a Mutex<Lifecycle>, keep_alive: bool) -> Option<Self> {
        let mut state = lifecycle.lock().unwrap();
        let Lifecycle::Accepting { channels } = &mut *state else {
            return None;
        };
        if keep_alive {
            *channels += 1;
        }
        Some(Self(keep_alive.then_some(lifecycle)))
    }

    fn release(&mut self, retire_if_idle: bool) {
        if let Some(lifecycle) = self.0.take() {
            let mut state = lifecycle.lock().unwrap();
            let Lifecycle::Accepting { channels } = &mut *state else {
                unreachable!("draining with a channel still reserved");
            };
            *channels -= 1;
            if retire_if_idle {
                state.close_if_idle();
            }
        }
    }
}

impl Drop for ChannelLease<'_> {
    fn drop(&mut self) {
        self.release(false);
    }
}

struct Transport {
    lifecycle: Mutex<Lifecycle>,
    mux: Mutex<Option<SshMux>>,
    instance: u32,
}

fn relay(mut local: Stream, stream: MuxStream, lease: ChannelLease<'_>) -> Result<()> {
    let (mut input, mut output) = stream.split();
    let abort = output.abort_handle();
    let mut send = local.try_clone()?;
    let upstream = thread::Builder::new()
        .name("zess-ssh-transport-send".into())
        .spawn(move || {
            let _ = io::copy(&mut send, &mut output);
        })?;
    let result = io::copy(&mut input, &mut local);
    let _ = local.shutdown(Shutdown::Read);
    abort();
    let _ = upstream.join();
    drop(input);
    // EOF tells the client that its channel is no longer counted by CloseIfIdle.
    drop(lease);
    let _ = local.set_write_timeout(Some(Duration::from_secs(2)));
    let _ = local.shutdown(Shutdown::Write);
    result?;
    Ok(())
}

fn serve_stream(
    mut local: Stream,
    transport: &Transport,
    profile: &str,
    options: &RemoteOptions,
    program: &Path,
) -> Result<()> {
    local.set_read_timeout(Some(CONNECT_TIMEOUT))?;
    local.set_write_timeout(Some(CONNECT_TIMEOUT))?;
    let Some(request) = read_control(&mut BufReader::new(&mut local))? else {
        return Ok(());
    };
    let (requested_profile, startup) = match request {
        Request::Open(request) => (request.profile.clone(), Some(request)),
        Request::OpenExisting { profile } => (profile, None),
        Request::CloseIfIdle { instance } => {
            let reply = if instance == transport.instance {
                transport.lifecycle.lock().unwrap().close_if_idle()
            } else {
                CloseReply::DifferentInstance
            };
            return framing::write(&mut local, &reply);
        }
    };
    ensure!(
        requested_profile == profile,
        "SSH transport profile mismatch"
    );
    // A passive session-list request must not keep a transport alive after the
    // last session or management channel leaves it.
    let Some(mut lease) = ChannelLease::reserve(&transport.lifecycle, startup.is_some()) else {
        return framing::write(&mut local, &OpenReply::Draining);
    };
    framing::write(&mut local, &OpenReply::Reserved)?;
    let stream = (|| {
        let mut mux = transport.mux.lock().unwrap();
        if mux
            .as_ref()
            .is_none_or(|transport| transport.mux().is_closed())
        {
            let Some(startup) = startup else {
                return Err(ConnectionError::retryable(anyhow!(
                    "the SSH transport is no longer available"
                )));
            };
            mux.take();
            match start_mux(
                local.try_clone().map_err(ConnectionError::retryable)?,
                options,
                program,
                startup,
            ) {
                Ok(started) => *mux = Some(started),
                Err(error) => {
                    lease.release(true);
                    return Err(error);
                }
            }
        }
        mux.as_ref()
            .unwrap()
            .mux()
            .open()
            .map_err(ConnectionError::retryable)
    })();

    let stream = match stream {
        Ok(stream) => stream,
        Err(error) => {
            framing::write(
                &mut local,
                &OpenReply::Failed {
                    error: ErrorReport::from_error(&error),
                    retryable: error.is_retriable(),
                },
            )?;
            return Ok(());
        }
    };

    framing::write(
        &mut local,
        &OpenReply::Opened {
            instance: transport.instance,
        },
    )?;
    local.set_read_timeout(None)?;
    local.set_write_timeout(None)?;
    relay(local, stream, lease)
}

fn read_args(mut args: impl Iterator<Item = OsString>) -> Result<(String, SshTarget)> {
    let profile = args
        .next()
        .and_then(|value| value.into_string().ok())
        .context("SSH transport profile missing")?;
    let host = args
        .next()
        .and_then(|value| value.into_string().ok())
        .context("SSH transport host missing")?;
    let mut target = SshTarget::new(host);
    while let Some(flag) = args.next() {
        let value = args
            .next()
            .context("SSH transport argument value missing")?;
        let text = |value: OsString| {
            value
                .into_string()
                .ok()
                .context("invalid SSH transport argument value")
        };
        match flag.to_str() {
            Some("--ssh-port") => target.port = Some(text(value)?.parse()?),
            Some("--ssh-user") => target.user = Some(text(value)?),
            Some("--ssh-identity") => target.identity_file = Some(value.into()),
            Some("--ssh-config") => target.config_file = Some(value.into()),
            Some("--ssh-jump") => target.jump_host = Some(text(value)?),
            _ => bail!("unknown SSH transport argument"),
        }
    }
    Ok((profile, target))
}

pub fn serve(args: impl Iterator<Item = OsString>) -> Result<()> {
    let (profile, target) = read_args(args)?;
    let endpoint = profile_endpoint(&profile)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(endpoint.log_path().with_extension("lock"))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(()),
        Err(error) => return Err(error.into()),
    }

    let ipc = NativeLocalIpc;
    let listener = ipc.bind(&endpoint)?;
    let options = crate::remote_options(target)?;
    let program = std::env::current_exe()?;
    let transport = Arc::new(Transport {
        lifecycle: Mutex::new(Lifecycle::Accepting { channels: 0 }),
        mux: Mutex::new(None),
        instance: std::process::id(),
    });
    let mut active: Vec<thread::JoinHandle<()>> = Vec::new();
    let mut idle_since = Instant::now();
    loop {
        match listener.accept_timeout(ACCEPT_INTERVAL) {
            Ok(local) => {
                let transport = transport.clone();
                let profile = profile.clone();
                let options = options.clone();
                let program = program.clone();
                let worker = thread::Builder::new()
                    .name("zess-ssh-transport-stream".into())
                    .spawn(move || {
                        let _ = serve_stream(local, &transport, &profile, &options, &program);
                    })?;
                active.push(worker);
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                ) => {}
            Err(error) => return Err(error.into()),
        }
        if matches!(*transport.lifecycle.lock().unwrap(), Lifecycle::Draining) {
            break;
        }
        active.retain(|worker| !worker.is_finished());
        if !active.is_empty() {
            idle_since = Instant::now();
        } else {
            let mux = transport.mux.lock().unwrap();
            let expired = match mux.as_ref() {
                None => idle_since.elapsed() >= CONNECT_TIMEOUT,
                Some(transport) => {
                    transport.mux().is_closed() || idle_since.elapsed() >= IDLE_TIMEOUT
                }
            };
            if expired {
                break;
            }
        }
    }
    drop(listener);
    for worker in active {
        let _ = worker.join();
    }
    Ok(())
}

pub fn is_command(arg: &OsStr) -> bool {
    arg == COMMAND
}
