use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use crossterm::event::{Event, KeyEventKind};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEventKind};
use zess_error::ErrorReport;
use zess_ipc::platform::{DaemonControl, NativeDaemonControl, ProcessWait};
use zess_ipc::{ReadEvents, SocketPath, Stream, WakeSignal, framing};
use zess_platform::{NativePlatform, Platform};
use zess_protocol::{
    ClientMessage, ConnectionError, MAX_INPUT_BYTES, MAX_MESSAGE_BYTES, ServerInstanceId,
    ServerMessage, SessionId, SessionStatus, VersionInfo,
};
#[cfg(test)]
use zess_ui::Frame;
use zess_ui::MouseKind;

mod client;
mod client_commands;
mod client_connection;
mod client_detach;
mod clipboard;
mod clipboard_actions;
mod clipboard_helper;
mod clipboard_write;
mod confirmation;
mod connection;
mod documents;
mod editor;
mod items;
mod multi_buffer;
mod pages;
mod presentation;
mod session_menu;
mod state;
mod statusline;
mod style;
mod terminal;
mod terminal_frame;
mod workbench;
mod workspace_view;

#[cfg(test)]
mod tests;

use client::run_client;
use client_connection::ClientConnection;
use client_detach::{ClientExit, Restart, ResumeClient};
#[cfg(test)]
use terminal_frame::TerminalRow;
use terminal_frame::{clip_to_width, render, sanitize};

pub use connection::{
    AuthenticationKind, AuthenticationPrompt, ByteProgress, ConnectionContext, ConnectionPage,
    ConnectionProgress, ConnectionTask, SessionCandidate,
};

pub use clipboard::{
    Clipboard, ClipboardJob, ClipboardReadJob, ClipboardWrite, ClipboardWriteJob, NativeClipboard,
    NoClipboardJob, Osc52Clipboard, TerminalClipboard,
};
pub use clipboard_helper::{CLIPBOARD_HELPER_ARG, run_clipboard_helper};
pub use session_menu::{
    SessionMenu, SessionMenuAction, SessionMenuCommand, SessionMenuEntries, SessionMenuEntry,
    SessionMenuEntryState, run_session_manager,
};
pub use state::RemoteStateCache;
pub use style::resolve_in as resolve_style;
pub use terminal::{CrosstermTerminal, TerminalIo};
pub use terminal_frame::TerminalRows;

const RECONNECT_INTERVAL: Duration = Duration::from_secs(1);
const MAX_CONNECT_ATTEMPTS: u8 = 5;
const ATTACH_TIMEOUT: Duration = Duration::from_secs(3);
const EVENT_POLL_INTERVAL: Duration = Duration::from_millis(16);
const DOUBLE_CLICK_INTERVAL: Duration = Duration::from_millis(400);
const SERVER_EXIT_TIMEOUT: Duration = Duration::from_secs(10);
const EXIT_NOTICE_TIMEOUT: Duration = Duration::from_secs(15);

/// Run the terminal client connected to a local zess server socket.
pub fn run(socket: &SocketPath) -> Result<()> {
    run_files(socket, &[])
}

/// Run the terminal client and open the requested files on the first attach.
pub fn run_files(socket: &SocketPath, files: &[PathBuf]) -> Result<()> {
    run_connection(LocalConnectionFactory(socket.clone()), files)
}

/// Launches the replacement client after the old transport and terminal have been released.
pub type RestartLauncher = Box<dyn FnOnce(zess_protocol::RestartPlan) -> Result<()> + Send>;

/// Creates a fresh transport for the first connection and each reconnect.
pub trait ConnectionFactory: Send {
    fn connect(
        &mut self,
        context: &ConnectionContext,
    ) -> Result<Box<dyn ConnectionStream>, ConnectionError>;

    /// Captures the launch target for this attachment before requesting a restart.
    fn prepare_restart(&self, _session: &SessionId, _client_id: &str) -> Result<RestartLauncher> {
        anyhow::bail!("This connection does not support restarting")
    }

    /// Whether to show the connection page while opening the first session.
    fn show_initial_progress(&self) -> bool {
        true
    }

    fn is_remote(&self) -> bool {
        false
    }

    fn display_target(&'_ self) -> &'_ str {
        "zess"
    }

    /// The Session Manager source key for this connection, when it names a remote host.
    fn session_menu_source(&self) -> Option<&str> {
        None
    }
}

/// Opens a session menu for the current attachment and its connection host.
pub trait SessionMenuLauncher {
    fn open(
        &self,
        session: &SessionId,
        workspace: &str,
        source: Option<&str>,
        wake: Arc<WakeSignal>,
    ) -> Result<Box<dyn SessionMenu>>;
}

/// Nonblocking byte transport consumed by the terminal event loop.
pub trait ConnectionStream: Read + Write + Send {
    fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()>;
    fn wake_on_activity(&mut self, _wake: Arc<WakeSignal>) -> io::Result<()> {
        Ok(())
    }
    fn wait_for_server_exit(&mut self, timeout: Duration) -> Result<bool>;
    fn session_id(&self) -> Option<&zess_protocol::SessionId> {
        None
    }
    /// Runs after the session has accepted this attachment.
    fn attached(&mut self) {}
    fn take_attach_notice(&mut self) -> Option<String> {
        None
    }
}

pub struct LocalConnection {
    input: Option<ReadEvents>,
    stream: Stream,
    process: Box<dyn ProcessWait>,
    session_id: Option<zess_protocol::SessionId>,
}

impl LocalConnection {
    pub fn new(stream: Stream, process: Box<dyn ProcessWait>) -> Self {
        Self {
            input: None,
            stream,
            process,
            session_id: None,
        }
    }

    #[must_use]
    pub fn with_session_id(mut self, session_id: zess_protocol::SessionId) -> Self {
        self.session_id = Some(session_id);
        self
    }
}

impl Read for LocalConnection {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        match &mut self.input {
            Some(input) => input.read(bytes),
            None => self.stream.read(bytes),
        }
    }
}

impl Write for LocalConnection {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.stream.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

impl ConnectionStream for LocalConnection {
    fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.stream.set_nonblocking(nonblocking)
    }

    fn wake_on_activity(&mut self, wake: Arc<WakeSignal>) -> io::Result<()> {
        let input = ReadEvents::new(&self.stream, wake)?;
        self.input = Some(input);
        Ok(())
    }

    fn wait_for_server_exit(&mut self, timeout: Duration) -> Result<bool> {
        self.process
            .wait(timeout)
            .context("wait for zess server to exit")
    }

    fn session_id(&self) -> Option<&zess_protocol::SessionId> {
        self.session_id.as_ref()
    }
}

pub struct LocalConnectionFactory(pub SocketPath);

impl ConnectionFactory for LocalConnectionFactory {
    fn show_initial_progress(&self) -> bool {
        false
    }

    fn connect(
        &mut self,
        context: &ConnectionContext,
    ) -> Result<Box<dyn ConnectionStream>, ConnectionError> {
        context
            .cancellation()
            .check()
            .map_err(ConnectionError::non_retryable)?;
        let stream = Stream::connect(&self.0)
            .with_context(|| format!("connect to zess socket {}", self.0.display()))
            .map_err(ConnectionError::retryable)?;
        let process = NativeDaemonControl
            .watch(&stream)
            .map_err(ConnectionError::retryable)?;
        Ok(Box::new(LocalConnection::new(stream, process)))
    }
}

/// Runs a terminal client over a reconnectable local or remote transport.
pub fn run_connection(factory: impl ConnectionFactory + 'static, files: &[PathBuf]) -> Result<()> {
    run_connection_with_platform(factory, files, &NativePlatform)
}

/// Runs a terminal client with host identity facts supplied by the launcher.
pub fn run_connection_with_platform(
    factory: impl ConnectionFactory + 'static,
    files: &[PathBuf],
    platform: &dyn Platform,
) -> Result<()> {
    let mut terminal = CrosstermTerminal::enter()?;
    let result = run_connection_with_devices_and_platform(
        factory,
        files,
        &mut terminal,
        &mut TerminalClipboard::default(),
        platform,
    );
    let restored = terminal.restore();
    result.and(restored)
}

/// Runs sessions in one terminal, letting the user switch after a synchronized detach.
pub fn run_with_session_menu(
    factory: Box<dyn ConnectionFactory>,
    files: &[PathBuf],
    launcher: &dyn SessionMenuLauncher,
) -> Result<()> {
    run_in_terminal(factory, files, None, launcher)
}

/// Resumes the saved workspace of an existing client without reopening startup files.
pub fn resume_with_session_menu(
    factory: Box<dyn ConnectionFactory>,
    session: &SessionId,
    client_id: &str,
    launcher: &dyn SessionMenuLauncher,
) -> Result<()> {
    run_in_terminal(
        factory,
        &[],
        Some(ResumeClient {
            session: session.clone(),
            client_id: client_id.to_owned(),
        }),
        launcher,
    )
}

fn run_in_terminal(
    factory: Box<dyn ConnectionFactory>,
    mut files: &[PathBuf],
    mut resume: Option<ResumeClient>,
    launcher: &dyn SessionMenuLauncher,
) -> Result<()> {
    let mut connection = ClientConnection::disconnected(factory);
    loop {
        let mut terminal = CrosstermTerminal::enter()?;
        let result = run_sessions(
            connection,
            std::mem::take(&mut files),
            &mut terminal,
            &mut TerminalClipboard::default(),
            &NativePlatform,
            Some(launcher),
            resume,
        );
        let restored = terminal.restore();
        drop(terminal);
        let restart = result?;
        restored?;
        let Some(restart) = restart else {
            return Ok(());
        };
        let Some((failed, client)) = restart.launch()? else {
            return Ok(());
        };
        connection = failed;
        resume = Some(client);
    }
}

/// Runs with caller-owned terminal and clipboard devices.
pub fn run_connection_with_devices(
    factory: impl ConnectionFactory + 'static,
    files: &[PathBuf],
    terminal: &mut impl TerminalIo,
    clipboard: &mut impl Clipboard,
) -> Result<()> {
    run_connection_with_devices_and_platform(factory, files, terminal, clipboard, &NativePlatform)
}

/// Runs the terminal client with host identity facts supplied by the launcher.
pub fn run_connection_with_devices_and_platform(
    factory: impl ConnectionFactory + 'static,
    files: &[PathBuf],
    terminal: &mut impl TerminalIo,
    clipboard: &mut impl Clipboard,
    platform: &dyn Platform,
) -> Result<()> {
    run_sessions(
        ClientConnection::disconnected(Box::new(factory)),
        files,
        terminal,
        clipboard,
        platform,
        None,
        None,
    )?;
    Ok(())
}

fn run_sessions(
    mut connection: ClientConnection,
    files: &[PathBuf],
    terminal: &mut impl TerminalIo,
    clipboard: &mut impl Clipboard,
    platform: &dyn Platform,
    launcher: Option<&dyn SessionMenuLauncher>,
    mut resume: Option<ResumeClient>,
) -> Result<Option<Restart>> {
    let files = files
        .iter()
        .map(|path| {
            path.to_str()
                .with_context(|| format!("file path is not valid UTF-8: {}", path.display()))
                .map(str::to_owned)
        })
        .collect::<Result<Vec<_>>>()?;
    let mut files = files;
    loop {
        let fresh_id;
        let identity = resume.take();
        let id = if let Some(client) = &identity {
            client.client_id.as_str()
        } else {
            fresh_id = client_id(platform)?;
            &fresh_id
        };
        match run_client(
            connection,
            id,
            identity.as_ref().map(|client| &client.session),
            &std::mem::take(&mut files),
            terminal,
            clipboard,
            launcher,
        )? {
            ClientExit::Quit => return Ok(None),
            ClientExit::Switch(next) => connection = ClientConnection::disconnected(next),
            ClientExit::Restart(restart) => return Ok(Some(restart)),
        }
    }
}

fn client_id(platform: &dyn Platform) -> Result<String> {
    static NEXT_CLIENT: AtomicU64 = AtomicU64::new(1);
    let nonce = NEXT_CLIENT
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
            value.checked_add(1)
        })
        .map_err(|_| anyhow::anyhow!("client namespace sequence exhausted"))?;
    let timestamp = platform
        .system_time()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    Ok(format!("{}-{timestamp}-{nonce}", platform.process_id()))
}

struct Connection {
    wake: Arc<WakeSignal>,
    stream: Box<dyn ConnectionStream>,
    expected_session: Option<SessionId>,
    input: framing::Decoder,
    message_stream: zess_protocol::chunks::MessageStream,
    output: VecDeque<Vec<u8>>,
    written: usize,
    write_error: Option<(anyhow::Error, Instant)>,
    transport_error: Option<anyhow::Error>,
    last_read: Option<Instant>,
    pending_attach: Option<ClientMessage>,
}

impl Connection {
    fn connect(
        mut stream: Box<dyn ConnectionStream>,
        wake: Arc<WakeSignal>,
        client_id: &str,
        files: &[String],
        expected_session: Option<&SessionId>,
        width: u16,
        height: u16,
    ) -> Result<Self, ConnectionError> {
        let expected_session = expected_session
            .cloned()
            .or_else(|| stream.session_id().cloned());
        stream
            .set_nonblocking(true)
            .map_err(ConnectionError::retryable)?;
        stream
            .wake_on_activity(wake.clone())
            .map_err(ConnectionError::retryable)?;
        let mut connection = Self {
            wake,
            stream,
            expected_session: expected_session.clone(),
            input: framing::Decoder::default(),
            message_stream: zess_protocol::chunks::MessageStream::default(),
            output: VecDeque::new(),
            written: 0,
            write_error: None,
            transport_error: None,
            last_read: None,
            pending_attach: Some(ClientMessage::Attach {
                expected_session,
                client_id: client_id.to_owned(),
                files: files.to_vec(),
                width,
                height,
                initial_documents: true,
            }),
        };
        connection
            .send(&ClientMessage::Hello {
                version: VersionInfo::new(zess_build::version()),
            })
            .map_err(ConnectionError::non_retryable)?;
        Ok(connection)
    }

    fn send(&mut self, message: &ClientMessage) -> serde_json::Result<()> {
        if !self.writable() {
            return Ok(());
        }
        let was_empty = self.output.is_empty();
        let bytes = framing::encode(message)?;
        if bytes.len() > MAX_INPUT_BYTES && message.can_chunk() {
            let json = std::str::from_utf8(&bytes).expect("JSON is UTF-8");
            for (part, last) in zess_protocol::chunks::json_parts(json, MAX_INPUT_BYTES) {
                self.output
                    .push_back(framing::encode(&ClientMessage::Chunk {
                        json: part.to_owned(),
                        last,
                    })?);
            }
        } else {
            self.output.push_back(bytes);
        }
        if was_empty {
            self.wake.signal();
        }
        Ok(())
    }

    fn peer_closed() -> anyhow::Error {
        anyhow::anyhow!("server closed the connection")
    }

    const fn writable(&self) -> bool {
        self.write_error.is_none() && self.transport_error.is_none()
    }

    fn flush_output(&mut self) {
        // Limit work per UI turn even while the peer is continuously writable.
        let mut budget = 64 * 1024;
        while budget > 0 {
            let Some(message) = self.output.front() else {
                break;
            };
            let end = message.len().min(self.written + budget);
            let error = match self.stream.write(&message[self.written..end]) {
                Ok(0) => Self::peer_closed(),
                Ok(count) => {
                    budget -= count;
                    self.written += count;
                    if self.written == message.len() {
                        self.output.pop_front();
                        self.written = 0;
                    }
                    continue;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => error.into(),
            };
            self.write_error = Some((error, Instant::now() + SERVER_EXIT_TIMEOUT));
            break;
        }
        if budget == 0 && !self.output.is_empty() {
            self.wake.signal();
        }
    }

    fn poll(&mut self) -> Result<Vec<ServerMessage>, ConnectionError> {
        const READS_PER_TURN: usize = 8;

        if let Some(error) = self.transport_error.take() {
            return Err(ConnectionError::retryable(error));
        }
        if self.writable() {
            self.flush_output();
        }
        let mut messages = Vec::new();
        let mut bytes = [0; 8192];
        let mut read_error = None;
        for read in 1..=READS_PER_TURN {
            match self.stream.read(&mut bytes) {
                Ok(0) => {
                    read_error = Some(Self::peer_closed());
                    break;
                }
                Ok(count) => {
                    if read == READS_PER_TURN {
                        self.wake.signal();
                    }
                    self.last_read = Some(Instant::now());
                    for fragment in bytes[..count].split_inclusive(|byte| *byte == b'\n') {
                        if let Some(message) = self
                            .input
                            .decode_fragment(fragment, MAX_MESSAGE_BYTES)
                            .map_err(ConnectionError::non_retryable)?
                        {
                            if self.pending_attach.is_some() {
                                match message {
                                    ServerMessage::Hello { version } => {
                                        VersionInfo::new(zess_build::version())
                                            .check_compatible(&version)?;
                                        let attach = self.pending_attach.take().unwrap();
                                        self.send(&attach)
                                            .map_err(ConnectionError::non_retryable)?;
                                    }
                                    ServerMessage::Rejected { reason } => {
                                        return Err(ConnectionError::non_retryable(
                                            anyhow::anyhow!("zess handshake rejected: {reason}"),
                                        ));
                                    }
                                    _ => {
                                        return Err(ConnectionError::non_retryable(
                                            anyhow::anyhow!(
                                                "expected zess Hello before server messages"
                                            ),
                                        ));
                                    }
                                }
                            } else if let ServerMessage::Chunk { json, last } = message {
                                if let Some(message) = self
                                    .message_stream
                                    .server(json, last)
                                    .map_err(ConnectionError::non_retryable)?
                                {
                                    messages.push(message);
                                }
                            } else {
                                messages.push(message);
                            }
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => {
                    read_error = Some(error.into());
                    break;
                }
            }
        }
        // The reader may publish a final exit or restart response after a failed write.
        let write_timed_out = self
            .write_error
            .as_ref()
            .is_some_and(|(_, deadline)| Instant::now() >= *deadline);
        if read_error.is_some() || write_timed_out {
            let error = self
                .write_error
                .take()
                .map(|(error, _)| error)
                .or(read_error)
                .expect("an ended read or expired write deadline should record a transport error");
            if messages.is_empty() {
                return Err(ConnectionError::retryable(error));
            }
            self.transport_error = Some(error);
            self.wake.signal();
        }
        Ok(messages)
    }

    fn wait_for_server_exit(&mut self) -> Result<()> {
        anyhow::ensure!(
            self.stream.wait_for_server_exit(SERVER_EXIT_TIMEOUT)?,
            "zess server did not exit within {} seconds",
            SERVER_EXIT_TIMEOUT.as_secs()
        );
        Ok(())
    }
}

struct ClientUiState {
    notice: Option<SessionStatus>,
    session_errors_dismissed: bool,
    dirty: bool,
}

impl ClientUiState {
    fn show_notice(&mut self, message: impl Into<String>) {
        self.show_status(SessionStatus {
            message: message.into(),
            ..Default::default()
        });
    }

    fn show_error(&mut self, error: ErrorReport) {
        self.show_status(error.into());
    }

    fn show_status(&mut self, status: SessionStatus) {
        self.notice = Some(status);
        self.dirty = true;
    }

    fn observe_session_errors(
        &mut self,
        previous: Option<&RemoteStateCache>,
        status: &SessionStatus,
    ) {
        if previous.is_none_or(|previous| previous.state.status.errors != status.errors) {
            self.session_errors_dismissed = false;
        }
    }

    fn notice<'a>(&'a self, status: &'a SessionStatus) -> Option<&'a SessionStatus> {
        self.notice.as_ref().or_else(|| {
            (!self.session_errors_dismissed && !status.errors.is_empty()).then_some(status)
        })
    }

    fn dismiss_notice(&mut self, remote: Option<&RemoteStateCache>) {
        if self.notice.take().is_some() {
            self.dirty = true;
        } else if !self.session_errors_dismissed
            && remote.is_some_and(|remote| !remote.state.status.errors.is_empty())
        {
            self.session_errors_dismissed = true;
            self.dirty = true;
        }
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "The clipboard reader retains one job or completed response, which it can resend for the same request."
)]
enum ClipboardRead<J = ClipboardJob> {
    Idle,
    Reading {
        server_instance: ServerInstanceId,
        id: u64,
        job: J,
    },
    Ready {
        server_instance: ServerInstanceId,
        id: u64,
        response: ClientMessage,
    },
}

impl<J: ClipboardReadJob> ClipboardRead<J> {
    fn attach(&mut self, server_instance: &ServerInstanceId) {
        match self {
            Self::Reading {
                server_instance: previous,
                ..
            }
            | Self::Ready {
                server_instance: previous,
                ..
            } if previous != server_instance => *self = Self::Idle,
            _ => {}
        }
    }

    fn request(
        &mut self,
        server_instance: &ServerInstanceId,
        id: u64,
        primary: bool,
        connection: &mut Connection,
        provider: &mut impl Clipboard<ReadJob = J>,
    ) -> Result<()> {
        self.attach(server_instance);
        match self {
            Self::Reading { id: current, .. } if *current == id => return Ok(()),
            Self::Ready {
                id: current,
                response,
                ..
            } if *current == id => {
                connection.send(response)?;
                return Ok(());
            }
            _ => {}
        }
        *self = match provider.read(primary) {
            Ok(job) => Self::Reading {
                server_instance: server_instance.clone(),
                id,
                job,
            },
            Err(error) => Self::Ready {
                server_instance: server_instance.clone(),
                id,
                response: clipboard_response(id, Err(error))?,
            },
        };
        if let Self::Ready { response, .. } = self {
            connection.send(response)?;
        }
        Ok(())
    }

    fn poll(&mut self, active: Option<&mut Connection>) -> Result<()> {
        if let Self::Reading {
            server_instance,
            id,
            job,
        } = self
            && let Some(result) = job.poll()
        {
            let (server_instance, id) = (server_instance.clone(), *id);
            *self = Self::Ready {
                server_instance,
                id,
                response: clipboard_response(id, result)?,
            };
            if let Some(active) = active
                && let Self::Ready { response, .. } = self
            {
                active.send(response)?;
            }
        }
        Ok(())
    }
}

fn clipboard_response(id: u64, result: Result<String>) -> Result<ClientMessage> {
    let (text, error) = match result {
        Ok(text) => (Some(text), None),
        Err(error) => (None, Some(ErrorReport::capture(&error))),
    };
    let response = ClientMessage::ClipboardResponse { id, text, error };
    if framing::encode(&response)?.len() > MAX_INPUT_BYTES {
        return Ok(ClientMessage::ClipboardResponse {
            id,
            text: None,
            error: Some(ErrorReport::message(
                "clipboard response exceeds the input limit",
            )),
        });
    }
    Ok(response)
}

struct Click {
    at: Instant,
    column: u16,
    row: u16,
}

#[derive(Default)]
enum ClickTracker {
    #[default]
    Idle,
    Pressed(Click),
    Released(Click),
}

enum ReceivedInput {
    Key(KeyEvent),
    Paste(String),
    Mouse(zess_ui::MouseEvent),
    Resize(u16, u16),
}

impl ReceivedInput {
    const fn is_key_or_paste(&self) -> bool {
        matches!(self, Self::Key(_) | Self::Paste(_))
    }
}

impl ClickTracker {
    // Observe even mouse events without an editor action. They can break a
    // double-click sequence, and replay must not measure the interval again.
    fn receive(&mut self, event: Event) -> Option<ReceivedInput> {
        if !matches!(event, Event::Mouse(_)) {
            *self = Self::default();
        }
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => Some(ReceivedInput::Key(key)),
            Event::Paste(text) => Some(ReceivedInput::Paste(text)),
            Event::Resize(width, height) => Some(ReceivedInput::Resize(width, height)),
            Event::Mouse(mouse) => Some(ReceivedInput::Mouse(zess_ui::MouseEvent {
                kind: self.at(mouse.kind, mouse.column, mouse.row, Instant::now())?,
                column: mouse.column,
                row: mouse.row,
            })),
            _ => None,
        }
    }

    fn at(
        &mut self,
        kind: MouseEventKind,
        column: u16,
        row: u16,
        now: Instant,
    ) -> Option<MouseKind> {
        match kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if let Self::Released(click) = self
                    && click.column == column
                    && click.row == row
                    && now.duration_since(click.at) < DOUBLE_CLICK_INTERVAL
                {
                    *self = Self::Idle;
                    return Some(MouseKind::DoubleClick);
                }
                *self = Self::Pressed(Click {
                    at: now,
                    column,
                    row,
                });
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if let Self::Pressed(click) = std::mem::take(self)
                    && click.column == column
                    && click.row == row
                {
                    *self = Self::Released(click);
                }
            }
            MouseEventKind::Moved => {
                if let Self::Pressed(click) | Self::Released(click) = self
                    && (click.column != column || click.row != row)
                {
                    *self = Self::Idle;
                }
            }
            _ => *self = Self::Idle,
        }
        mouse_kind(kind)
    }
}

const fn mouse_kind(kind: MouseEventKind) -> Option<MouseKind> {
    match kind {
        MouseEventKind::Down(MouseButton::Left) => Some(MouseKind::Press),
        MouseEventKind::Drag(MouseButton::Left) => Some(MouseKind::Drag),
        MouseEventKind::Up(MouseButton::Left) => Some(MouseKind::Release),
        MouseEventKind::ScrollUp => Some(MouseKind::ScrollUp),
        MouseEventKind::ScrollDown => Some(MouseKind::ScrollDown),
        _ => None,
    }
}

fn encode_key(event: KeyEvent) -> Option<String> {
    let modifiers = event.modifiers;
    let key = match event.code {
        KeyCode::Esc => "Esc".to_owned(),
        KeyCode::Enter => "Enter".to_owned(),
        KeyCode::Backspace => "Backspace".to_owned(),
        KeyCode::Delete => "Delete".to_owned(),
        KeyCode::Tab => "Tab".to_owned(),
        KeyCode::BackTab => "S-Tab".to_owned(),
        KeyCode::Left => "Left".to_owned(),
        KeyCode::Right => "Right".to_owned(),
        KeyCode::Up => "Up".to_owned(),
        KeyCode::Down => "Down".to_owned(),
        KeyCode::Home => "Home".to_owned(),
        KeyCode::End => "End".to_owned(),
        KeyCode::PageUp => "PageUp".to_owned(),
        KeyCode::PageDown => "PageDown".to_owned(),
        KeyCode::Char(character) => {
            let character = if modifiers.contains(KeyModifiers::CONTROL) {
                character.to_ascii_lowercase()
            } else {
                character
            };
            let mut prefix = String::new();
            if modifiers.contains(KeyModifiers::CONTROL) {
                prefix.push_str("C-");
            }
            if modifiers.contains(KeyModifiers::ALT) {
                prefix.push_str("A-");
            }
            format!("{prefix}{character}")
        }
        _ => return None,
    };

    Some(key)
}
