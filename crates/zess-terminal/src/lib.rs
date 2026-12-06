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
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use zess_error::ErrorReport;
use zess_ipc::platform::{DaemonControl, NativeDaemonControl, ProcessWait};
use zess_ipc::{ReadEvents, SocketPath, Stream, WakeSignal, framing};
use zess_platform::{NativePlatform, Platform};
use zess_protocol::{
    ClientMessage, CommandAction, ConnectionError, MAX_INPUT_BYTES, MAX_MESSAGE_BYTES,
    ServerInstanceId, ServerMessage, SessionId, SessionStatus, VersionInfo,
};
use zess_ui::{Frame, MouseEvent, MouseKind};

mod client_commands;
mod client_connection;
mod client_detach;
mod clipboard;
mod clipboard_actions;
mod clipboard_helper;
mod clipboard_write;
mod connection;
mod documents;
mod editor;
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

use client_commands::{ClientCommands, OperationCompletion, ReplayAfter};
use client_connection::{
    AttachMetadata, AttachRequest, ClientConnection, ClientSnapshot, SnapshotSource, StateUpdate,
};
use client_detach::{ClientDetach, LeaveTarget, OfflineExit};
use clipboard_actions::ClipboardActions;
#[cfg(test)]
use terminal_frame::TerminalRow;
use terminal_frame::{PresentedFrame, clip_to_width, render, sanitize};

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

/// Run the terminal client connected to a local zess server socket.
pub fn run(socket: &SocketPath) -> Result<()> {
    run_files(socket, &[])
}

/// Run the terminal client and open the requested files on the first attach.
pub fn run_files(socket: &SocketPath, files: &[PathBuf]) -> Result<()> {
    run_connection(LocalConnectionFactory(socket.clone()), files)
}

/// Creates a fresh transport for the first connection and each reconnect.
pub trait ConnectionFactory: Send {
    fn connect(
        &mut self,
        context: &ConnectionContext,
    ) -> Result<Box<dyn ConnectionStream>, ConnectionError>;

    /// Whether to show the connection page while opening the first session.
    fn show_initial_progress(&self) -> bool {
        true
    }

    fn is_remote(&self) -> bool {
        false
    }

    fn display_target(&self) -> &str {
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
    let mut terminal = CrosstermTerminal::enter()?;
    let result = run_sessions(
        factory,
        files,
        &mut terminal,
        &mut TerminalClipboard::default(),
        &NativePlatform,
        Some(launcher),
    );
    let restored = terminal.restore();
    result.and(restored)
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
        Box::new(factory),
        files,
        terminal,
        clipboard,
        platform,
        None,
    )
}

fn run_sessions(
    mut factory: Box<dyn ConnectionFactory>,
    files: &[PathBuf],
    terminal: &mut impl TerminalIo,
    clipboard: &mut impl Clipboard,
    platform: &dyn Platform,
    launcher: Option<&dyn SessionMenuLauncher>,
) -> Result<()> {
    let files = files
        .iter()
        .map(|path| {
            path.to_str()
                .with_context(|| format!("file path is not valid UTF-8: {}", path.display()))
                .map(str::to_owned)
        })
        .collect::<Result<Vec<_>>>()?;
    let mut files = files;
    while let Some(next) = run_client(
        factory,
        &client_id(platform)?,
        &std::mem::take(&mut files),
        terminal,
        clipboard,
        launcher,
    )? {
        factory = next;
    }
    Ok(())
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

    fn poll(&mut self) -> Result<Vec<ServerMessage>, ConnectionError> {
        const READS_PER_TURN: usize = 8;

        let peer_closed = || anyhow::anyhow!("server closed the connection");
        // Limit work per UI turn even while the peer is continuously readable/writable.
        let mut budget = 64 * 1024;
        while budget > 0 && self.transport_error.is_none() {
            let Some(message) = self.output.front() else {
                break;
            };
            let end = message.len().min(self.written + budget);
            match self.stream.write(&message[self.written..end]) {
                Ok(0) => {
                    self.transport_error = Some(peer_closed());
                    break;
                }
                Ok(count) => {
                    budget -= count;
                    self.written += count;
                    if self.written == message.len() {
                        self.output.pop_front();
                        self.written = 0;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => {
                    self.transport_error = Some(error.into());
                    break;
                }
            }
        }
        if budget == 0 && !self.output.is_empty() {
            self.wake.signal();
        }
        let mut messages = Vec::new();
        let mut bytes = [0; 8192];
        for read in 1..=READS_PER_TURN {
            match self.stream.read(&mut bytes) {
                Ok(0) => {
                    self.transport_error.get_or_insert_with(peer_closed);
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
                    self.transport_error.get_or_insert_with(|| error.into());
                    break;
                }
            }
        }
        // A final Exited or Detached can still be readable after a failed write.
        if messages.is_empty()
            && let Some(error) = self.transport_error.take()
        {
            return Err(ConnectionError::retryable(error));
        }
        if self.transport_error.is_some() {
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
    clicks: ClickTracker,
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

enum TerminalFocus {
    Local,
    Remote { generation: u64, focused: bool },
}

impl TerminalFocus {
    const fn new(remote: bool) -> Self {
        if remote {
            Self::Remote {
                generation: 0,
                focused: true,
            }
        } else {
            Self::Local
        }
    }

    const fn is_remote(&self) -> bool {
        matches!(self, Self::Remote { .. })
    }

    const fn message(&self) -> Option<ClientMessage> {
        let Self::Remote {
            generation,
            focused,
        } = *self
        else {
            return None;
        };
        Some(ClientMessage::TerminalFocus {
            generation,
            focused,
        })
    }

    fn observe(
        &mut self,
        focused: bool,
        workbench: &mut workbench::Workbench,
        connection: &mut ClientConnection,
    ) -> Result<()> {
        let Self::Remote {
            generation,
            focused: previous,
        } = self
        else {
            return Ok(());
        };
        if *previous == focused {
            return Ok(());
        }
        *generation += 1;
        *previous = focused;
        if !focused {
            workbench.invalidate_page_patch_revisions();
        }
        if let Some(active) = connection.attached_mut()
            && let Some(message) = self.message()
        {
            active.send(&message)?;
        }
        Ok(())
    }

    fn filter_message(&self, message: ServerMessage) -> Option<ServerMessage> {
        match message {
            ServerMessage::ResourceForFocusGeneration {
                focus_generation,
                replaceable,
                mut update,
            } => {
                let current = matches!(self, Self::Remote { generation, focused: true }
                    if *generation == focus_generation);
                if !current {
                    if replaceable {
                        return None;
                    }
                    update.patch_revision = None;
                }
                Some(ServerMessage::Resource { update })
            }
            ServerMessage::Resource { mut update } if matches!(self, Self::Remote { generation, .. } if *generation != 0) =>
            {
                update.patch_revision = None;
                Some(ServerMessage::Resource { update })
            }
            message => Some(message),
        }
    }
}

struct EmbeddedSessionMenu {
    layer: session_menu::SessionManagerLayer,
    presented: Option<Frame>,
}

impl EmbeddedSessionMenu {
    fn new(menu: Box<dyn SessionMenu>, catalog: zess_plugin::BindingCatalog) -> Self {
        Self {
            layer: session_menu::SessionManagerLayer::new(menu, catalog),
            presented: None,
        }
    }

    fn render(
        &mut self,
        terminal: &mut impl TerminalIo,
        state: &zess_protocol::SessionSnapshot,
        (width, height): (u16, u16),
        notice: Option<&SessionStatus>,
        dirty: bool,
        presented: &mut Option<PresentedFrame>,
    ) -> Result<()> {
        let frame = self.layer.frame(
            width,
            height,
            state.styles.clone(),
            state.editor_options.mouse,
        );
        terminal.set_mouse_capture(frame.mouse_enabled)?;
        if dirty || self.presented.as_ref() != Some(&frame) {
            render(terminal.writer(), &frame, width, height, notice, presented)?;
            self.presented = Some(frame);
        }
        Ok(())
    }

    fn event(
        &mut self,
        event: Event,
        clicks: &mut ClickTracker,
        (width, height): (u16, u16),
        scroll_lines: usize,
    ) -> Result<SessionMenuAction> {
        let action = self.layer.event(event, clicks, width, height, scroll_lines);
        self.presented = None;
        action
    }
}

fn run_client<C: Clipboard>(
    factory: Box<dyn ConnectionFactory>,
    client_id: &str,
    files: &[String],
    terminal: &mut impl TerminalIo,
    provider: &mut C,
    launcher: Option<&dyn SessionMenuLauncher>,
) -> Result<Option<Box<dyn ConnectionFactory>>> {
    let wake = terminal.wake_signal();
    let (mut width, mut height) = terminal.size().unwrap_or((80, 24));
    let show_initial_progress = factory.show_initial_progress();
    let mut terminal_focus = TerminalFocus::new(factory.is_remote());
    let mut page = ConnectionPage::new(factory.display_target().to_owned());
    terminal.set_mouse_capture(false)?;
    let mut presented = None;
    if show_initial_progress {
        let initial = page.frame(width, height, None);
        render(
            terminal.writer(),
            &initial,
            width,
            height,
            None,
            &mut presented,
        )?;
    }
    let mut connection = ClientConnection::disconnected(factory);
    let mut frame = Frame {
        width,
        height,
        ..Frame::default()
    };
    let mut commands = ClientCommands::new();
    let mut remote_state: Option<RemoteStateCache> = None;
    let mut pages_available = false;
    let mut workbench = workbench::Workbench::default();
    let mut positions = workspace_view::WorkspaceViewSync::default();
    let mut detach = ClientDetach::Idle;
    let mut session_manager: Option<EmbeddedSessionMenu> = None;
    let mut effects = VecDeque::<workbench::Effect>::new();
    let mut clipboard = ClipboardActions::new();
    let mut ui = ClientUiState {
        notice: Some("Connecting to zess server...".into()),
        session_errors_dismissed: false,
        dirty: true,
        clicks: ClickTracker::default(),
    };

    loop {
        let Some(next) = connection.advance(
            &mut page,
            &mut ui,
            &wake,
            &AttachRequest {
                client_id,
                files,
                session: remote_state.as_ref().map(|state| &state.session_id),
                size: (width, height),
            },
        )?
        else {
            return Ok(None);
        };
        connection = next;

        if let (Some(active), Some(remote)) = (connection.synchronized_mut(), &remote_state) {
            ui.dirty |= commands.queue_workspace_action(&remote.state, &mut workbench);
            commands.submit_ready(&remote.server_instance, active, &mut workbench, &mut ui)?;
        }

        let messages = match connection.active_mut().map(Connection::poll).transpose() {
            Ok(messages) => messages.unwrap_or_default(),
            Err(error) => {
                let source = ErrorReport::from_error(&error);
                connection = connection.disconnected_after(error);
                if matches!(connection, ClientConnection::Disconnected { .. }) {
                    ui.show_error(ErrorReport {
                        message: "Disconnected; reconnecting".into(),
                        source: Some(Box::new(source)),
                    });
                }
                ui.dirty = true;
                Vec::new()
            }
        };
        for message in messages {
            let Some(message) = terminal_focus.filter_message(message) else {
                continue;
            };
            let primary_write = matches!(&message, ServerMessage::ClipboardWritePrimary { .. });
            match message {
                ServerMessage::Hello { .. } => anyhow::bail!("unexpected duplicate zess Hello"),
                message @ (ServerMessage::AttachPending
                | ServerMessage::Attached { .. }
                | ServerMessage::Snapshot { .. }
                | ServerMessage::AttachConfirmed
                | ServerMessage::Delta { .. }) => {
                    let (next, update) =
                        connection.accept_state(message, remote_state.as_ref(), &mut ui)?;
                    connection = next;
                    let ClientSnapshot {
                        snapshot: next_state,
                        source,
                    } = match update {
                        StateUpdate::Unchanged => continue,
                        StateUpdate::Disconnected => break,
                        StateUpdate::AwaitingConfirmation(catalog) => {
                            workbench.statuslines.invalidate();
                            workbench.set_catalog(catalog);
                            continue;
                        }
                        StateUpdate::Delta(next_state) => {
                            ui.observe_session_errors(
                                remote_state.as_ref(),
                                &next_state.state.status,
                            );
                            workbench.synchronize(&next_state.state);
                            remote_state = Some(next_state);
                            ui.dirty = true;
                            continue;
                        }
                        StateUpdate::Snapshot { snapshot, catalog } => {
                            workbench.statuslines.invalidate();
                            if let Some(catalog) = catalog {
                                workbench.set_catalog(catalog);
                            }
                            snapshot
                        }
                    };
                    commands.workspace_snapshot(&next_state.state.workspace);
                    let reconnecting = remote_state.is_some();
                    ui.observe_session_errors(remote_state.as_ref(), &next_state.state.status);
                    let keep_local_position = remote_state.as_ref().is_some_and(|previous| {
                        !workbench.detach_synchronized()
                            || !positions.is_saved(&workbench.workspace_view(&previous.state))
                    });
                    workbench.synchronize(&next_state.state);
                    remote_state = Some(next_state);
                    let SnapshotSource::Attachment(AttachMetadata {
                        epoch,
                        workspace_view,
                        documents,
                    }) = source
                    else {
                        if matches!(source, SnapshotSource::Resync)
                            && let Some(active) = connection.attached_mut()
                        {
                            let server = &remote_state.as_ref().unwrap().server_instance;
                            commands.query_outstanding(active, server, &ReplayAfter::Resync)?;
                        }
                        if ui
                            .notice
                            .as_ref()
                            .is_some_and(|notice| notice.errors.is_empty())
                        {
                            ui.notice = None;
                        }
                        ui.dirty = true;
                        continue;
                    };
                    let server = &remote_state.as_ref().unwrap().server_instance;
                    let previous_epoch = workbench.pages.attach(epoch, server);
                    if reconnecting {
                        workbench.reconnect();
                    }
                    let remote = remote_state.as_ref().unwrap();
                    let state = &remote.state;
                    if (!reconnecting || (previous_epoch != epoch && !keep_local_position))
                        && let Some(saved) = &workspace_view
                    {
                        workbench.restore(saved, state)?;
                        if !reconnecting && !files.is_empty() {
                            workbench.focus_opened(state);
                        }
                    }
                    for document in documents {
                        workbench.documents.mark_subscribed(document.buffer_id);
                        effects.extend(workbench.apply_document(
                            zess_protocol::document::DocumentEvent::Snapshot(document),
                            state,
                        )?);
                    }
                    positions.attach(workspace_view);
                    detach.reattached();
                    clipboard.attach(&remote.server_instance);
                    let active = connection
                        .attached_mut()
                        .expect("the attachment has been accepted");
                    if let Some(message) = terminal_focus.message() {
                        active.send(&message)?;
                    }
                    active.stream.attached();
                    ui.notice = active.stream.take_attach_notice().map(SessionStatus::from);
                    if ui.notice.is_none()
                        && terminal_focus.is_remote()
                        && let Some(error) =
                            zess_text::HelixSyntaxProvider::shared().configuration_error()
                    {
                        ui.show_error(ErrorReport::capture(error));
                    }
                    commands.query_outstanding(
                        active,
                        &remote.server_instance,
                        &ReplayAfter::Attach,
                    )?;
                    active.send(&ClientMessage::Resize { width, height })?;
                    workbench.resize_pages(width, height);
                    ui.dirty = true;
                }
                ServerMessage::Bindings(catalog) => {
                    workbench.statuslines.invalidate();
                    workbench.set_catalog(catalog);
                    ui.dirty = true;
                }
                ServerMessage::Document(event) => {
                    let state = remote_state
                        .as_ref()
                        .context("document arrived before Session snapshot")?;
                    effects.extend(workbench.apply_document(event, &state.state)?);
                    ui.dirty = true;
                }
                ServerMessage::FormattedStatusline { id, result } => {
                    match workbench.statuslines.receive(id, result) {
                        Ok(changed) => ui.dirty |= changed,
                        Err(error) => ui.show_error(error),
                    }
                }
                ServerMessage::Chunk { .. } => {
                    unreachable!("the connection assembles message chunks")
                }
                ServerMessage::Resource { update } => {
                    let state = remote_state
                        .as_ref()
                        .context("resource arrived before Session snapshot")?;
                    effects.extend(workbench.apply_resource(update, &state.state)?);
                    ui.dirty = true;
                }
                ServerMessage::ResourceForFocusGeneration { .. } => {
                    unreachable!("resource focus generation was handled before dispatch")
                }
                ServerMessage::ResourceCacheInvalidated { entries, reason } => {
                    workbench.invalidate_resource_cache(&entries, reason);
                    ui.dirty = true;
                }
                ServerMessage::WorkspaceViewSaved => positions.acknowledge()?,
                message @ ServerMessage::CommandResult { .. } => {
                    if let Some(remote) = &remote_state {
                        effects.extend(commands.receive_result(
                            message,
                            &mut connection,
                            remote,
                            &mut workbench,
                            &mut ui,
                        )?);
                    }
                }
                ServerMessage::Detached { disposition } => {
                    return detach.complete(disposition, &mut connection);
                }
                ServerMessage::ClipboardWrite { text }
                | ServerMessage::ClipboardWritePrimary { text } => {
                    clipboard.copy(primary_write, text);
                }
                ServerMessage::ClipboardRead { id, primary } => {
                    if connection.attached()
                        && let Some(state) = &remote_state
                    {
                        clipboard.read(state.server_instance.clone(), id, primary);
                    }
                }
                ServerMessage::Rejected { reason } => {
                    connection = connection.fail(anyhow::anyhow!(
                        "zess server rejected the client: {}",
                        sanitize(&reason)
                    ));
                    ui.dirty = true;
                    break;
                }
                ServerMessage::Exited => {
                    connection
                        .active_mut()
                        .context("server exit has no connection")?
                        .wait_for_server_exit()?;
                    return Ok(None);
                }
                ServerMessage::Status { .. } => anyhow::bail!("unexpected server status response"),
            }
        }
        let now = Instant::now();
        connection = connection.expire(now, &mut ui);
        if let Some(error) = clipboard.poll(provider, terminal.writer(), &mut connection)? {
            ui.show_error(ErrorReport::capture(&error));
        }

        let synchronized = connection.synchronized() && remote_state.is_some();
        if pages_available != synchronized {
            workbench.set_pages_available(synchronized);
            if !synchronized {
                workbench.editor.clear_pending_theme_preview();
            }
            pages_available = synchronized;
        }
        let editing = remote_state.is_some()
            && !page.needs_attention()
            && !matches!(connection, ClientConnection::Failed { .. });
        if let Some((id, result)) = clipboard.take_local_result()
            && let Some(state) = &remote_state
        {
            effects.extend(workbench.paste_clipboard(id, result, &state.state)?);
            ui.dirty = true;
        }
        if synchronized && let Some(state) = &remote_state {
            effects.extend(workbench.retire_unused_git_documents(&state.state));
        }
        while let Some(effect) = effects.pop_front() {
            match effect {
                workbench::Effect::Command(action) => {
                    let completion = OperationCompletion::for_action(&action);
                    if synchronized {
                        if let CommandAction::SetTheme { name, .. } = &action {
                            workbench
                                .editor
                                .hold_theme_preview(commands.interaction(), name);
                        }
                        commands.enqueue(action, completion);
                    } else {
                        let reason = "Workspace unavailable; command was not submitted";
                        completion.not_submitted(&mut workbench, commands.interaction(), reason);
                        ui.show_notice(reason);
                    }
                }
                workbench::Effect::ReloadDocument { buffer_id } => {
                    if synchronized {
                        commands.enqueue_reload(buffer_id);
                    } else {
                        workbench.documents.cancel_queued_reload(buffer_id);
                        ui.show_notice("Workspace unavailable; command was not submitted");
                    }
                }
                workbench::Effect::OpenDocument { .. }
                | workbench::Effect::OpenComparisonSource { .. }
                | workbench::Effect::OpenFileReferences { .. }
                    if !synchronized =>
                {
                    ui.show_notice("Workspace unavailable; command was not submitted");
                }
                workbench::Effect::OpenDocument { view_id, path } => {
                    commands.enqueue(
                        CommandAction::OpenDocument { path },
                        OperationCompletion::OpenDocument { view_id },
                    );
                }
                workbench::Effect::OpenComparisonSource { source, path, line } => {
                    commands.enqueue(
                        CommandAction::OpenComparisonSource {
                            source_buffer_id: source.buffer_id,
                            path,
                            line,
                        },
                        OperationCompletion::DocumentLocationOpened { source },
                    );
                }
                workbench::Effect::OpenFileReferences {
                    source,
                    source_path,
                    references,
                } => {
                    commands.enqueue(
                        CommandAction::OpenFileReferences {
                            source_path,
                            references,
                        },
                        OperationCompletion::DocumentLocationOpened { source },
                    );
                }
                workbench::Effect::ClipboardRead { id, primary } => {
                    clipboard.read_for_editor(id, primary);
                }
                workbench::Effect::ClipboardWrite { primary, text } => {
                    clipboard.copy(primary, text);
                }
                workbench::Effect::Notice(message) => ui.show_notice(message),
                workbench::Effect::Error(error) => ui.show_error(error),
                workbench::Effect::OpenSessionManager => {
                    if !detach.requested()
                        && let Some(state) = &remote_state
                    {
                        match launcher.context("Session Manager is unavailable").and_then(
                            |launcher| {
                                launcher.open(
                                    &state.session_id,
                                    &state.state.workspace_root,
                                    connection
                                        .factory()
                                        .and_then(|factory| factory.session_menu_source()),
                                    wake.clone(),
                                )
                            },
                        ) {
                            Ok(menu) => {
                                let catalog =
                                    workbench.editor.catalog().cloned().unwrap_or_default();
                                session_manager = Some(EmbeddedSessionMenu::new(menu, catalog));
                                ui.clicks = ClickTracker::default();
                            }
                            Err(error) => ui.show_error(ErrorReport::capture(&error)),
                        }
                    }
                }
            }
            ui.dirty = true;
        }
        if let (Some(active), Some(remote)) = (connection.synchronized_mut(), &remote_state) {
            for request in workbench.documents.requests() {
                active.send(&ClientMessage::Document(request))?;
            }
            for request in workbench.statuslines.requests() {
                active.send(&request)?;
            }
            if let Some(interest) = workbench.pages.cache_interest() {
                active.send(&interest)?;
            }
            for message in workbench.pages.take_ready_requests(&workbench.documents) {
                active.send(&message)?;
            }
            let saved = workbench.workspace_view_ready()
                && workbench.detach_synchronized()
                && positions.synchronize(workbench.workspace_view(&remote.state), active)?;
            if saved {
                commands.acknowledge_saved_pages(active, &remote.server_instance)?;
            }
            let ready_to_detach = saved && commands.is_idle() && clipboard.is_idle();
            if let Some(notice) =
                detach.send_if_ready(active, &workbench, &remote.state, ready_to_detach)?
            {
                ui.show_notice(notice);
            }
        }
        ui.dirty |= workbench.poll_syntax() || workbench.statuslines.loading_due(now);
        if let (Some(manager), Some(remote)) = (&mut session_manager, &remote_state) {
            manager.render(
                terminal,
                &remote.state,
                (width, height),
                ui.notice(&remote.state.status),
                ui.dirty,
                &mut presented,
            )?;
            ui.dirty = false;
        } else if ui.dirty || !connection.attached() {
            if editing {
                frame = workbench.render(&remote_state.as_ref().unwrap().state, width, height)?;
            }
            terminal.set_mouse_capture(frame.mouse_enabled && editing && !detach.requested())?;
            if !terminal.mouse_capture() {
                ui.clicks = ClickTracker::default();
            }
            let (width, height) = terminal.size().unwrap_or((frame.width, frame.height));
            if editing {
                let status = &remote_state.as_ref().unwrap().state.status;
                let notice = ui.notice(status).filter(|notice| {
                    !notice.errors.is_empty()
                        || detach.requested()
                        || (!workbench.editor.external_prompt()
                            && (synchronized || !workbench.editor.prompt_active()))
                });
                render(
                    terminal.writer(),
                    &frame,
                    width,
                    height,
                    notice,
                    &mut presented,
                )?;
            } else if show_initial_progress
                || remote_state.is_some()
                || matches!(connection, ClientConnection::Failed { .. })
            {
                let failure;
                let notice = match &connection {
                    ClientConnection::Failed { error, .. } => {
                        page.failed = true;
                        failure = SessionStatus::from_error(error);
                        Some(&failure)
                    }
                    ClientConnection::Disconnected { .. } => ui.notice.as_ref(),
                    _ => None,
                };
                let panel = page.frame_with_notice(
                    width,
                    height,
                    remote_state.as_ref().map(|_| &frame),
                    notice,
                );
                render(
                    terminal.writer(),
                    &panel,
                    width,
                    height,
                    None,
                    &mut presented,
                )?;
            }
            ui.dirty = false;
        }
        let poll_timeout = workbench
            .statuslines
            .loading_poll_timeout(Instant::now(), EVENT_POLL_INTERVAL);
        let Some(event) = terminal.poll_event(poll_timeout)? else {
            continue;
        };
        let new_input = match &event {
            Event::Paste(_) => true,
            Event::Key(key) => key.kind != KeyEventKind::Release,
            _ => false,
        };
        let observed_focus = match event {
            Event::FocusGained => Some(true),
            Event::FocusLost => Some(false),
            _ => new_input.then_some(true),
        };
        if let Some(focused) = observed_focus {
            ui.dirty |= workbench.set_terminal_focused(focused);
            terminal_focus.observe(focused, &mut workbench, &mut connection)?;
        }
        if matches!(event, Event::FocusGained | Event::FocusLost) {
            continue;
        }
        if let Some(manager) = &mut session_manager
            && !matches!(event, Event::Resize(..))
        {
            if matches!(event, Event::Mouse(_)) && !terminal.mouse_capture() {
                continue;
            }
            let scroll_lines = remote_state.as_ref().map_or_else(
                || {
                    zess_protocol::SessionSnapshot::default()
                        .editor_options
                        .scroll_lines
                },
                |remote| remote.state.editor_options.scroll_lines,
            );
            if new_input {
                ui.dismiss_notice(remote_state.as_ref());
            }
            match manager.event(event, &mut ui.clicks, (width, height), scroll_lines) {
                Ok(SessionMenuAction::Continue | SessionMenuAction::Prompt { .. }) => {}
                Ok(SessionMenuAction::Close) => session_manager = None,
                Ok(SessionMenuAction::Switch(factory)) => {
                    let state = &remote_state.as_ref().unwrap().state;
                    let notice =
                        match detach.request(&workbench, state, LeaveTarget::Switch(factory)) {
                            Ok(()) => {
                                session_manager = None;
                                "Synchronizing before switching sessions…".into()
                            }
                            Err(notice) => notice,
                        };
                    ui.show_notice(notice);
                }
                Err(error) => {
                    ui.show_error(ErrorReport::capture(&error));
                }
            }
            ui.dirty = true;
            continue;
        }
        if !editing && !connection.attached() {
            let cancel = matches!(&event, Event::Key(key)
                if key.kind != KeyEventKind::Release && (key.code == KeyCode::Esc
                    || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
                    || (key.code == KeyCode::Char('z') && key.modifiers.contains(KeyModifiers::CONTROL))));
            if cancel {
                let Some(next) = connection.cancel(&mut page)? else {
                    return Ok(None);
                };
                connection = next;
                ui.dirty = true;
                continue;
            }
            if page.cancelling {
                continue;
            }
            if matches!(connection, ClientConnection::Failed { .. })
                && matches!(&event, Event::Key(key) if key.kind != KeyEventKind::Release && key.code == KeyCode::Char('r'))
            {
                connection = connection.restart(&mut page);
                continue;
            }
            if page.event(&event) {
                ui.dirty = true;
                continue;
            }
        }
        if synchronized && new_input {
            ui.dismiss_notice(remote_state.as_ref());
        }
        if !matches!(event, Event::Mouse(_)) {
            ui.clicks = ClickTracker::default();
        }
        if let Event::Resize(new_width, new_height) = event {
            presented = None;
            width = new_width;
            height = new_height;
            workbench.resize_pages(width, height);
            ui.dirty = true;
            if connection.attached()
                && let Some(active) = connection.active_mut()
            {
                active.send(&ClientMessage::Resize { width, height })?;
            }
            continue;
        }
        if !editing || detach.blocks_input() {
            continue;
        }
        let state = &remote_state.as_ref().unwrap().state;
        let result = match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                if key.code == KeyCode::Char('z') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    let notice = match detach.request(&workbench, state, LeaveTarget::Detach) {
                        Ok(()) => "Synchronizing before detach…".into(),
                        Err(notice) => notice,
                    };
                    ui.show_notice(notice);
                    Ok(Vec::new())
                } else if detach.requested() && key.code == KeyCode::Esc {
                    detach.cancel();
                    ui.notice = None;
                    Ok(Vec::new())
                } else {
                    let Some(key) = encode_key(key) else { continue };
                    workbench.key(&key, state, width)
                }
            }
            Event::Paste(text) => workbench.paste(&text, state),
            Event::Mouse(mouse) if terminal.mouse_capture() => {
                let Some(kind) = ui
                    .clicks
                    .at(mouse.kind, mouse.column, mouse.row, Instant::now())
                else {
                    continue;
                };
                workbench.mouse(
                    &MouseEvent {
                        kind,
                        column: mouse.column,
                        row: mouse.row,
                    },
                    state,
                    width,
                    height,
                )
            }
            _ => continue,
        };
        commands.next_interaction();
        workbench.cancel_document_jump();
        match result {
            Ok(next) => {
                for effect in next {
                    if !synchronized && let workbench::Effect::Command(action) = &effect {
                        if let Some(exit) = OfflineExit::for_action(action, &workbench, state) {
                            if let Some(notice) = workbench.offline_leave_notice(state) {
                                ui.show_notice(notice);
                            } else if !commands.is_idle() {
                                ui.show_notice(
                                    "Workspace unavailable; reconnect to resolve pending commands before leaving",
                                );
                            } else {
                                match exit {
                                    OfflineExit::Quit => return Ok(None),
                                    OfflineExit::StopServer => anyhow::bail!(
                                        "Workspace unavailable; the client exited and the server stop was not requested"
                                    ),
                                }
                            }
                            continue;
                        }
                        let reason = "Workspace unavailable; command was not submitted";
                        OperationCompletion::for_action(action).not_submitted(
                            &mut workbench,
                            commands.interaction(),
                            reason,
                        );
                        ui.show_notice(reason);
                    } else {
                        effects.push_back(effect);
                    }
                }
            }
            Err(error) => ui.show_error(ErrorReport::capture(&error)),
        }
        ui.dirty = true;
    }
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

impl ClickTracker {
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
