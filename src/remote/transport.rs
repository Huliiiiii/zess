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
use zess_ipc::{
    LocalIpc, NativeLocalIpc, SocketPath, Stream, framing,
    platform::{DaemonControl, DaemonSpec, NativeDaemonControl},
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

pub const COMMAND: &str = "ssh-transport";
const CONNECT_INTERVAL: Duration = Duration::from_millis(20);
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const CONTROL_LIMIT: usize = 64 * 1024;

#[derive(Deserialize, Serialize)]
struct OpenStream {
    profile: String,
    askpass: PathBuf,
}

#[derive(Deserialize, Serialize)]
enum OpenReply {
    Progress(RemoteProgress),
    Opened,
    Failed { message: String, retryable: bool },
}

fn profile_endpoint(profile: &str) -> Result<SocketPath> {
    ensure!(
        profile.len() == 64 && profile.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid SSH transport profile"
    );
    SocketPath::for_ssh_transport(&profile[..32])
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
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

fn connect_local(
    ipc: &dyn LocalIpc,
    endpoint: &SocketPath,
    spec: &DaemonSpec,
    target: &SshTarget,
) -> Result<Stream, ConnectionError> {
    match ipc.connect(endpoint) {
        Ok(stream) => return Ok(stream),
        Err(error) if connection_missing(&error) => {}
        Err(error) => return Err(ConnectionError::retryable(error)),
    }
    let child = NativeDaemonControl
        .spawn(spec)
        .map_err(ConnectionError::retryable)?;
    child.reap().map_err(ConnectionError::retryable)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        target.check_cancelled()?;
        match ipc.connect(endpoint) {
            Ok(stream) => return Ok(stream),
            Err(error) if connection_missing(&error) && Instant::now() < deadline => {
                thread::sleep(CONNECT_INTERVAL);
            }
            Err(error) => {
                return Err(ConnectionError::retryable(error).context(format!(
                    "connect to local SSH transport. See {}",
                    spec.log_path.display()
                )));
            }
        }
    }
}

fn read_control<T: serde::de::DeserializeOwned>(reader: &mut impl BufRead) -> Result<T> {
    let bytes = framing::read(reader, CONTROL_LIMIT)?.context("SSH transport closed")?;
    Ok(framing::decode(&bytes)?)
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
}

impl Read for CancellableInput<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        loop {
            self.target.check().map_err(io::Error::other)?;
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

pub fn open(
    options: &RemoteOptions,
    ipc: Arc<dyn LocalIpc>,
    program: &Path,
) -> Result<Stream, ConnectionError> {
    let target = &options.target;
    target.check_cancelled()?;
    let profile = ssh_transport_profile(target, program, &SystemProcessRunner)?;
    let endpoint = profile_endpoint(&profile).map_err(ConnectionError::non_retryable)?;
    let spec = daemon_spec(target, program, &profile, &endpoint);
    let mut local = connect_local(ipc.as_ref(), &endpoint, &spec, target)?;
    let broker;
    let askpass = if let Some(askpass) = &target.askpass {
        askpass
    } else {
        broker = AskpassBroker::start(
            ipc,
            program.to_path_buf(),
            target.cancellation.clone().unwrap_or_default(),
            Arc::new(ConsolePrompt),
        )
        .map_err(ConnectionError::retryable)?;
        broker.config()
    };
    local
        .set_read_timeout(Some(CONNECT_INTERVAL))
        .map_err(ConnectionError::retryable)?;
    local
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(ConnectionError::retryable)?;
    framing::write(
        &mut local,
        &OpenStream {
            profile,
            askpass: askpass.endpoint.as_path().to_path_buf(),
        },
    )
    .map_err(ConnectionError::retryable)?;

    let mut reader = BufReader::new(CancellableInput {
        local: &mut local,
        target,
    });
    loop {
        match read_control(&mut reader).map_err(ConnectionError::retryable)? {
            OpenReply::Progress(event) => {
                if let Some(progress) = &target.progress {
                    progress.report(event);
                } else if let RemoteProgress::Diagnostic(message) = event {
                    eprint!("{message}");
                }
            }
            OpenReply::Opened => break,
            OpenReply::Failed { message, retryable } => {
                return Err(if retryable {
                    ConnectionError::retryable(anyhow!(message))
                } else {
                    ConnectionError::non_retryable(anyhow!(message))
                });
            }
        }
    }
    target.check_cancelled()?;
    local
        .set_read_timeout(None)
        .map_err(ConnectionError::retryable)?;
    local
        .set_write_timeout(None)
        .map_err(ConnectionError::retryable)?;
    Ok(local)
}

pub(super) fn read_response<T: serde::de::DeserializeOwned>(
    local: &mut Stream,
    target: &SshTarget,
) -> Result<T, ConnectionError> {
    local
        .set_read_timeout(Some(CONNECT_INTERVAL))
        .map_err(ConnectionError::retryable)?;
    let mut reader = BufReader::new(CancellableInput { local, target });
    let response = zess_remote::read_request(&mut reader);
    target.check_cancelled()?;
    response.map_err(ConnectionError::retryable)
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
    transport
}

fn relay(mut local: Stream, stream: MuxStream) -> Result<()> {
    let (mut input, mut output) = stream.split();
    let abort = output.abort_handle();
    let mut send = local.try_clone()?;
    let upstream = thread::Builder::new()
        .name("zess-ssh-transport-send".into())
        .spawn(move || {
            let _ = io::copy(&mut send, &mut output);
        })?;
    let result = io::copy(&mut input, &mut local);
    let _ = local.set_write_timeout(Some(Duration::from_secs(2)));
    let _ = local.shutdown(Shutdown::Write);
    let _ = local.shutdown(Shutdown::Read);
    abort();
    let _ = upstream.join();
    result?;
    Ok(())
}

fn serve_stream(
    mut local: Stream,
    shared: &Mutex<Option<SshMux>>,
    profile: &str,
    options: &RemoteOptions,
    program: &Path,
) -> Result<()> {
    local.set_read_timeout(Some(Duration::from_secs(5)))?;
    local.set_write_timeout(Some(Duration::from_secs(5)))?;
    let request: OpenStream = read_control(&mut BufReader::new(&mut local))?;
    ensure!(request.profile == profile, "SSH transport profile mismatch");
    let stream = (|| {
        let mut shared = shared.lock().unwrap();
        if shared
            .as_ref()
            .is_none_or(|transport| transport.mux().is_closed())
        {
            shared.take();
            *shared = Some(start_mux(
                local.try_clone().map_err(ConnectionError::retryable)?,
                options,
                program,
                request,
            )?);
        }
        shared
            .as_ref()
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
                    message: format!("{error:#}"),
                    retryable: error.is_retriable(),
                },
            )?;
            return Ok(());
        }
    };

    framing::write(&mut local, &OpenReply::Opened)?;
    local.set_read_timeout(None)?;
    local.set_write_timeout(None)?;
    relay(local, stream)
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
    let shared = Arc::new(Mutex::new(None));
    let mut active: Vec<thread::JoinHandle<()>> = Vec::new();
    let mut idle_since = Instant::now();
    loop {
        match listener.accept_timeout(Duration::from_millis(250)) {
            Ok(local) => {
                let shared = shared.clone();
                let profile = profile.clone();
                let options = options.clone();
                let program = program.clone();
                let worker = thread::Builder::new()
                    .name("zess-ssh-transport-stream".into())
                    .spawn(move || {
                        let _ = serve_stream(local, &shared, &profile, &options, &program);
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
        active.retain(|worker| !worker.is_finished());
        if !active.is_empty() {
            idle_since = Instant::now();
        } else {
            let disconnected = shared
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|transport| transport.mux().is_closed());
            if disconnected || idle_since.elapsed() >= IDLE_TIMEOUT {
                break;
            }
        }
    }
    Ok(())
}

pub fn is_command(arg: &OsStr) -> bool {
    arg == COMMAND
}
