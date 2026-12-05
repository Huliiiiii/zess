use std::{
    borrow::Cow,
    collections::{HashMap, HashSet, VecDeque},
    io::{self, Read, Write},
    ops::Range,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use crossterm::{
    SynchronizedUpdate,
    cursor::{Hide, MoveTo, SetCursorStyle, Show},
    event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind},
    queue,
    style::{Attribute, Print, ResetColor, SetAttribute, SetBackgroundColor},
    terminal::{Clear, ClearType},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use zess_ipc::platform::{DaemonControl, NativeDaemonControl, ProcessWait};
use zess_ipc::{ReadEvents, SocketPath, Stream, WakeSignal, framing};
use zess_platform::{NativePlatform, Platform};
use zess_plugin::HostRequest;
use zess_protocol::{
    ClientActionKind, ClientMessage, CommandAction, CommandOutcome, CommandTarget, ConnectionError,
    MAX_INPUT_BYTES, MAX_MESSAGE_BYTES, RequestId, Retriable, ServerInstanceId, ServerMessage,
    SessionId, VersionInfo, editor_events::EventSource,
};
use zess_ui::{
    CursorShape, Frame, FrameRow, MouseEvent, MouseKind, Span, TextStyle, fitting_prefix,
};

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
mod workbench;
mod workspace_view;

#[cfg(test)]
mod tests;

use clipboard_actions::ClipboardActions;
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
        client_id(platform)?,
        std::mem::take(&mut files),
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

#[derive(Clone, Copy)]
enum AttachKind {
    Retained,
    Pending,
}

struct AttachMetadata {
    workspace_view: Option<zess_protocol::workspace_view::WorkspaceView>,
    server_instance: ServerInstanceId,
    epoch: u64,
    documents: Vec<zess_protocol::document::DocumentSnapshot>,
}

enum Attachment {
    AwaitingResponse(AttachKind),
    AwaitingSnapshot(AttachKind, AttachMetadata),
    Confirming {
        metadata: AttachMetadata,
        snapshot: Box<RemoteStateCache>,
    },
}

type ConnectionResult = (
    Box<dyn ConnectionFactory>,
    Result<Box<dyn ConnectionStream>, ConnectionError>,
);

enum ClientConnection {
    Disconnected {
        retry_at: Instant,
        attempts: u8,
    },
    Connecting {
        task: ConnectionTask<ConnectionResult>,
        attempts: u8,
    },
    Failed(anyhow::Error),
    Attaching {
        connection: Connection,
        attachment: Attachment,
        deadline: Instant,
        attempts: u8,
    },
    Attached(Connection),
}

impl ClientConnection {
    fn active_mut(&mut self) -> Option<&mut Connection> {
        match self {
            Self::Attaching { connection, .. } | Self::Attached(connection) => Some(connection),
            Self::Disconnected { .. } | Self::Connecting { .. } | Self::Failed(_) => None,
        }
    }

    fn attached(&self) -> bool {
        matches!(self, Self::Attached(_))
    }

    fn attachment_mut(&mut self) -> Option<&mut Attachment> {
        match self {
            Self::Attaching { attachment, .. } => Some(attachment),
            _ => None,
        }
    }

    fn retry_or_fail(&mut self, error: ConnectionError) {
        let attempts = match self {
            Self::Connecting { attempts, .. } | Self::Attaching { attempts, .. } => *attempts,
            Self::Attached(_) => 0,
            Self::Disconnected { .. } | Self::Failed(_) => return,
        };
        *self = if attempts >= MAX_CONNECT_ATTEMPTS || !error.is_retriable() {
            Self::Failed(error.into_cause())
        } else {
            Self::Disconnected {
                retry_at: Instant::now() + RECONNECT_INTERVAL,
                attempts,
            }
        };
    }

    fn finish_attach(&mut self) {
        let old = std::mem::replace(
            self,
            Self::Disconnected {
                retry_at: Instant::now(),
                attempts: 0,
            },
        );
        *self = match old {
            Self::Attaching { connection, .. } | Self::Attached(connection) => {
                Self::Attached(connection)
            }
            disconnected => disconnected,
        };
    }
}

fn requested_theme(action: &CommandAction) -> Option<&str> {
    let CommandAction::Request {
        request: HostRequest::Action { name, argument },
        ..
    } = action
    else {
        return None;
    };
    if name != "theme" {
        return None;
    }
    argument["argument"]
        .as_str()
        .filter(|name| !name.is_empty())
}

enum OperationCompletion {
    None,
    Theme,
    PageCommand,
    Definition,
    WorkspaceAction {
        id: u64,
        acknowledged_change: Option<ClientActionKind>,
    },
    PagePrompt {
        subscription_id: u64,
        purpose: String,
    },
    OpenDocument {
        view_id: u64,
    },
    DocumentLocationOpened {
        source: zess_protocol::workspace_view::DocumentPane,
    },
    DiscardScratch {
        buffer_id: u64,
    },
    Reload {
        buffer_id: u64,
    },
}

impl OperationCompletion {
    fn for_action(action: &CommandAction) -> Self {
        match action {
            action if requested_theme(action).is_some() => Self::Theme,
            CommandAction::PagePrompt {
                subscription_id,
                purpose,
                ..
            } => Self::PagePrompt {
                subscription_id: *subscription_id,
                purpose: purpose.clone(),
            },
            CommandAction::Invoke {
                target: CommandTarget::Page { .. },
                ..
            }
            | CommandAction::Request {
                target: CommandTarget::Page { .. },
                ..
            } => Self::PageCommand,
            CommandAction::DiscardScratch { buffer_id, .. } => Self::DiscardScratch {
                buffer_id: *buffer_id,
            },
            CommandAction::GotoDefinition { .. } => Self::Definition,
            CommandAction::Request {
                target: CommandTarget::Document { buffer_id },
                request: HostRequest::Action { name, .. },
            } if name == "reload" => Self::Reload {
                buffer_id: *buffer_id,
            },
            _ => Self::None,
        }
    }

    fn not_submitted(&self, workbench: &mut workbench::Workbench, interaction: u64, reason: &str) {
        match self {
            Self::Theme => {
                workbench.editor.finish_theme_preview(interaction);
            }
            Self::PagePrompt {
                subscription_id,
                purpose,
            } => workbench.page_prompt_result(
                *subscription_id,
                purpose,
                &CommandOutcome::Failed {
                    message: reason.into(),
                },
            ),
            Self::DiscardScratch { buffer_id } => workbench.scratch_discard_result(*buffer_id),
            Self::Reload { buffer_id } => workbench.documents.cancel_queued_reload(*buffer_id),
            Self::None
            | Self::PageCommand
            | Self::Definition
            | Self::WorkspaceAction { .. }
            | Self::OpenDocument { .. }
            | Self::DocumentLocationOpened { .. } => {}
        }
    }
}

struct PendingOperation {
    completion: OperationCompletion,
    interaction: u64,
    server_instance: ServerInstanceId,
}

struct CommandLedger {
    server_instance: Option<ServerInstanceId>,
    next_request_id: u64,
    operations: HashMap<RequestId, PendingOperation>,
    page_acks: HashSet<RequestId>,
}

impl CommandLedger {
    fn new() -> Self {
        Self {
            server_instance: None,
            next_request_id: 1,
            operations: HashMap::new(),
            page_acks: HashSet::new(),
        }
    }

    fn request_id(&mut self) -> Result<RequestId> {
        let sequence = self.next_request_id;
        self.next_request_id = sequence
            .checked_add(1)
            .context("client request ID sequence exhausted")?;
        Ok(RequestId(sequence))
    }

    fn attach(&mut self, server_instance: ServerInstanceId) -> Result<()> {
        anyhow::ensure!(
            self.server_instance
                .as_ref()
                .is_none_or(|previous| previous == &server_instance),
            "the original zess server is no longer available"
        );
        self.server_instance = Some(server_instance);
        Ok(())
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

    fn poll(&mut self, connection: &mut ClientConnection) -> Result<()> {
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
            if connection.attached()
                && let Some(active) = connection.active_mut()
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
        Err(error) => (None, Some(format!("{error:#}"))),
    };
    let response = ClientMessage::ClipboardResponse { id, text, error };
    if framing::encode(&response)?.len() > MAX_INPUT_BYTES {
        return Ok(ClientMessage::ClipboardResponse {
            id,
            text: None,
            error: Some("clipboard contents exceed the input limit".into()),
        });
    }
    Ok(response)
}

struct QueuedCommand {
    interaction: u64,
    server_instance: ServerInstanceId,
    action: CommandAction,
    completion: OperationCompletion,
}

enum CommandScope {
    Workspace,
    Document(u64),
    Independent,
}

impl QueuedCommand {
    fn scope(&self) -> CommandScope {
        match &self.action {
            CommandAction::ClientExit { .. }
            | CommandAction::Command { .. }
            | CommandAction::CommandLine { .. }
            | CommandAction::Paste { .. } => CommandScope::Workspace,
            CommandAction::Request {
                request: HostRequest::Action { name, .. },
                ..
            } if name == "exit" => CommandScope::Workspace,
            CommandAction::Request {
                request: HostRequest::Action { name, .. },
                ..
            } if matches!(name.as_str(), "open" | "new" | "config-reload" | "buffers") => {
                CommandScope::Independent
            }
            CommandAction::Invoke { target, .. } | CommandAction::Request { target, .. } => {
                match target {
                    CommandTarget::View { buffer_id, .. }
                    | CommandTarget::Document { buffer_id } => CommandScope::Document(*buffer_id),
                    CommandTarget::Page { .. } => CommandScope::Independent,
                }
            }
            CommandAction::Observe {
                source: EventSource::View { buffer_id, .. },
                ..
            }
            | CommandAction::CloseBuffer { buffer_id, .. }
            | CommandAction::ClosePageDocument { buffer_id, .. }
            | CommandAction::DiscardScratch { buffer_id, .. }
            | CommandAction::GotoDefinition { buffer_id, .. }
            | CommandAction::Save { buffer_id, .. } => CommandScope::Document(*buffer_id),
            CommandAction::OpenComparisonSource {
                source_buffer_id, ..
            } => CommandScope::Document(*source_buffer_id),
            CommandAction::Observe {
                source: EventSource::Page { .. },
                ..
            }
            | CommandAction::AcknowledgeClientAction { .. }
            | CommandAction::ApplyPagePatch { .. }
            | CommandAction::StageWorktreeDeletion { .. }
            | CommandAction::RestoreWorktreeDeletion { .. }
            | CommandAction::PagePrompt { .. }
            | CommandAction::OpenDocument { .. }
            | CommandAction::OpenFileReferences { .. } => CommandScope::Independent,
        }
    }
}

struct ClientUiState {
    notice: Option<String>,
    dirty: bool,
    clicks: ClickTracker,
    commands: VecDeque<QueuedCommand>,
}

impl ClientUiState {
    fn ready_command(
        &mut self,
        workbench: &workbench::Workbench,
        ledger: &CommandLedger,
    ) -> Option<QueuedCommand> {
        let mut waiting_for_workspace = false;
        for (index, command) in self.commands.iter().enumerate() {
            match command.scope() {
                CommandScope::Workspace
                    if !ledger.operations.is_empty()
                        || !workbench.documents.workspace_command_ready() =>
                {
                    waiting_for_workspace = true;
                }
                CommandScope::Document(buffer)
                    if waiting_for_workspace || !workbench.documents.command_ready(buffer) => {}
                _ => return self.commands.remove(index),
            }
        }
        None
    }
}

fn sanitize(text: &str) -> Cow<'_, str> {
    if !text.chars().any(char::is_control) {
        return Cow::Borrowed(text);
    }
    let mut escaped = String::with_capacity(text.len());

    for character in text.chars() {
        match character {
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            '\u{1b}' => escaped.push_str("\\x1b"),
            character if character.is_control() => {
                escaped.push_str(&format!("\\u{{{:x}}}", character as u32));
            }
            character => escaped.push(character),
        }
    }

    Cow::Owned(escaped)
}

struct TerminalRow<'a> {
    spans: &'a [Span],
    text: Vec<Cow<'a, str>>,
    styles: &'a HashMap<String, TextStyle>,
}

impl<'a> TerminalRow<'a> {
    fn new(row: Option<&'a FrameRow>, styles: &'a HashMap<String, TextStyle>) -> Self {
        let spans = row.map_or(&[][..], |row| row.spans.as_slice());
        let text = spans.iter().map(|span| sanitize(&span.text)).collect();
        Self {
            spans,
            text,
            styles,
        }
    }

    fn style(&self, span: &Span) -> TextStyle {
        let resolve = |role: &str| style::resolve_in(role, self.styles);
        let mut base = self
            .styles
            .get("ui.background")
            .cloned()
            .unwrap_or_default();
        if let Some(role) = span.base_style.as_deref() {
            base = base.patch(&resolve(role));
        }
        base.patch(&resolve(&span.style))
    }

    fn same_style(&self, span: &Span, previous: &Self, old_span: &Span, same_styles: bool) -> bool {
        let same_roles = span.style == old_span.style && span.base_style == old_span.base_style;
        (same_styles && same_roles) || self.style(span) == previous.style(old_span)
    }

    fn unchanged_prefix(&self, previous: &Self, width: u16, same_styles: bool) -> (usize, u16) {
        let mut shared_bytes = 0;
        for ((span, text), (old_span, old_text)) in self
            .spans
            .iter()
            .zip(&self.text)
            .zip(previous.spans.iter().zip(&previous.text))
        {
            if !self.same_style(span, previous, old_span, same_styles) {
                break;
            }
            if text == old_text {
                shared_bytes += text.len();
                continue;
            }
            shared_bytes += text
                .bytes()
                .zip(old_text.bytes())
                .take_while(|(a, b)| a == b)
                .count();
            break;
        }
        if shared_bytes == 0 {
            return (0, 0);
        }
        if self
            .text
            .iter()
            .chain(&previous.text)
            .all(|part| part.is_ascii())
        {
            let columns = shared_bytes.min(usize::from(width));
            return (columns, columns as u16);
        }

        let current = self.text.concat();
        let previous = previous.text.concat();
        let mut current = current.graphemes(true);
        let mut previous = previous.graphemes(true);
        let mut bytes = 0;
        let mut columns = 0;
        loop {
            let current = current.next();
            let previous = previous.next();
            // A standalone zero-width grapheme can affect its preceding cell.
            if current
                .into_iter()
                .chain(previous)
                .any(|text| text.width() == 0)
            {
                return (0, 0);
            }
            let (Some(current), Some(previous)) = (current, previous) else {
                break;
            };
            let size = current.width();
            if current != previous
                || bytes + current.len() > shared_bytes
                || columns + size > usize::from(width)
            {
                break;
            }
            bytes += current.len();
            columns += size;
        }
        (bytes, columns as u16)
    }

    fn fitted(&self, width: u16) -> (usize, usize) {
        fitting_prefix(
            self.text.iter().map(|text| text.as_ref()),
            usize::from(width),
        )
    }

    fn unchanged_suffix(
        &self,
        previous: &Self,
        end: usize,
        old_end: usize,
        same_styles: bool,
    ) -> usize {
        if self.text.iter().map(|part| part.len()).sum::<usize>() != end
            || previous.text.iter().map(|part| part.len()).sum::<usize>() != old_end
        {
            return end;
        }

        // Composed panes retain their own spans. Equal trailing spans in rows of
        // equal visible width occupy the same columns.
        let mut shared = 0;
        for ((span, text), (old_span, old_text)) in self
            .spans
            .iter()
            .zip(&self.text)
            .rev()
            .zip(previous.spans.iter().zip(&previous.text).rev())
        {
            if text != old_text || !self.same_style(span, previous, old_span, same_styles) {
                break;
            }
            shared += text.len();
        }
        if shared == 0 {
            return end;
        }

        // A style boundary can split a grapheme, and a zero-width grapheme
        // needs its preceding cell to survive any update there.
        let at_cell_start = |parts: &[Cow<'_, str>], offset| {
            parts.iter().all(|part| part.is_ascii())
                || parts
                    .concat()
                    .grapheme_indices(true)
                    .any(|(index, grapheme)| index == offset && grapheme.width() != 0)
        };
        let start = end - shared;
        if at_cell_start(&self.text, start) && at_cell_start(&previous.text, old_end - shared) {
            start
        } else {
            end
        }
    }

    fn write(&self, stdout: &mut impl Write, bytes: Range<usize>) -> Result<()> {
        let mut start = 0;
        for (span, text) in self.spans.iter().zip(&self.text) {
            if start >= bytes.end {
                break;
            }
            let end = start + text.len();
            let visible_start = start.max(bytes.start);
            let visible_end = end.min(bytes.end);
            if visible_start < visible_end {
                let span_start = visible_start - start;
                let span_end = visible_end - start;
                style::apply(stdout, &self.style(span))?;
                queue!(stdout, Print(&text[span_start..span_end]))?;
            }
            start = end;
        }
        queue!(stdout, SetAttribute(Attribute::Reset), ResetColor)?;
        Ok(())
    }
}

/// Incrementally presents rows within a fixed terminal area starting at the top left.
#[derive(Default)]
pub struct TerminalRows {
    size: (u16, u16),
    rows: Vec<FrameRow>,
    styles: HashMap<String, TextStyle>,
}

impl TerminalRows {
    fn write(
        &mut self,
        stdout: &mut impl Write,
        rows: &[FrameRow],
        styles: &HashMap<String, TextStyle>,
        (width, height): (u16, u16),
    ) -> Result<()> {
        let same_size = self.size == (width, height);
        let same_styles = same_size && self.styles == *styles;
        let background = styles
            .get("ui.background")
            .and_then(|style| style.background);
        let previous_background = self
            .styles
            .get("ui.background")
            .and_then(|style| style.background);
        let background_changed = background != previous_background;

        for row in 0..height {
            let current_row = rows.get(usize::from(row));
            let old_row = self.rows.get(usize::from(row));
            if same_styles && current_row == old_row {
                continue;
            }

            let current = TerminalRow::new(current_row, styles);
            let (end, columns) = current.fitted(width);
            let (start, column, end, repaint_tail) = if same_size {
                let old = TerminalRow::new(old_row, &self.styles);
                let (start, column) = current.unchanged_prefix(&old, width, same_styles);
                let (old_end, old_columns) = old.fitted(width);
                let end = if columns == old_columns && start < end {
                    current.unchanged_suffix(&old, end, old_end, same_styles)
                } else {
                    end
                };
                let repaint_tail = columns < old_columns || background_changed;
                if start >= end && (!repaint_tail || columns == usize::from(width)) {
                    continue;
                }
                (start, column, end, repaint_tail)
            } else {
                (0, 0, end, background.is_some())
            };

            queue!(stdout, MoveTo(column, row))?;
            if !same_size {
                queue!(
                    stdout,
                    SetAttribute(Attribute::Reset),
                    ResetColor,
                    Clear(ClearType::CurrentLine)
                )?;
            }
            current.write(stdout, start..end)?;
            if repaint_tail && columns < usize::from(width) {
                queue!(stdout, MoveTo(columns as u16, row))?;
                if let Some(color) = background {
                    queue!(
                        stdout,
                        SetBackgroundColor(style::color(color)),
                        Print(" ".repeat(usize::from(width) - columns)),
                        ResetColor
                    )?;
                } else {
                    queue!(stdout, Clear(ClearType::UntilNewLine))?;
                }
            }
        }

        self.size = (width, height);
        self.rows.clear();
        self.rows.extend_from_slice(rows);
        self.styles.clone_from(styles);
        Ok(())
    }

    /// Presents a complete terminal screen using row styles.
    pub fn present(
        &mut self,
        stdout: &mut impl Write,
        rows: &[FrameRow],
        styles: &HashMap<String, TextStyle>,
        size: (u16, u16),
    ) -> Result<()> {
        if self.size == size && self.rows == rows && self.styles == *styles {
            return Ok(());
        }

        let mut previous = std::mem::take(self);
        stdout
            .sync_update(|stdout| previous.write(stdout, rows, styles, size))
            .context("flush terminal rows")??;
        *self = previous;
        Ok(())
    }
}

#[derive(PartialEq)]
struct TerminalFooter {
    left: String,
    right: Option<(u16, String)>,
    style: Option<TextStyle>,
}

struct PresentedFrame {
    size: (u16, u16),
    body: TerminalRows,
    footer: TerminalFooter,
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
        if let ClientConnection::Attached(active) = connection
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

enum Detach {
    Idle,
    Waiting(Option<Box<dyn ConnectionFactory>>),
    Sent(Option<Box<dyn ConnectionFactory>>),
}

impl Detach {
    fn requested(&self) -> bool {
        !matches!(self, Self::Idle)
    }

    fn reattached(&mut self) {
        if let Self::Sent(next_session) = self {
            *self = Self::Waiting(next_session.take());
        }
    }

    fn send_if_ready(
        &mut self,
        active: &mut Connection,
        workbench: &workbench::Workbench,
        state: &zess_protocol::SessionSnapshot,
        ready: bool,
    ) -> Result<Option<String>> {
        let Self::Waiting(next_session) = self else {
            return Ok(None);
        };
        if let Some(notice) = workbench.leave_notice(state) {
            *self = Self::Idle;
            return Ok(Some(notice));
        }
        if ready {
            active.send(&ClientMessage::Detach)?;
            *self = Self::Sent(next_session.take());
        }
        Ok(None)
    }

    fn into_next_session(self) -> Option<Box<dyn ConnectionFactory>> {
        match self {
            Self::Idle => None,
            Self::Waiting(next_session) | Self::Sent(next_session) => next_session,
        }
    }
}

enum OfflineExit {
    Quit,
    StopServer,
}

impl OfflineExit {
    fn for_action(
        action: &CommandAction,
        workbench: &workbench::Workbench,
        state: &zess_protocol::SessionSnapshot,
    ) -> Option<Self> {
        let CommandAction::Request {
            target,
            request: HostRequest::Action { name, .. },
        } = action
        else {
            return None;
        };
        match name.as_str() {
            "exit" => Some(Self::StopServer),
            "quit" => match target {
                CommandTarget::View { buffer_id, .. } | CommandTarget::Document { buffer_id }
                    if workbench.is_last_document_pane(*buffer_id, state) =>
                {
                    Some(Self::Quit)
                }
                _ => None,
            },
            _ => None,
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
        notice: Option<&str>,
        presented: &mut Option<PresentedFrame>,
    ) -> Result<()> {
        let frame = self.layer.frame(
            width,
            height,
            state.styles.clone(),
            state.editor_options.mouse,
        );
        terminal.set_mouse_capture(frame.mouse_enabled)?;
        if self.presented.as_ref() != Some(&frame) {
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
    client_id: String,
    files: Vec<String>,
    terminal: &mut impl TerminalIo,
    provider: &mut C,
    launcher: Option<&dyn SessionMenuLauncher>,
) -> Result<Option<Box<dyn ConnectionFactory>>> {
    let wake = terminal.wake_signal();
    let (mut width, mut height) = terminal.size().unwrap_or((80, 24));
    let show_initial_progress = factory.show_initial_progress();
    let mut terminal_focus = TerminalFocus::new(factory.is_remote());
    let mut page = ConnectionPage::new(factory.display_target().to_owned());
    let mut factory = Some(factory);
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
    let mut connection = ClientConnection::Disconnected {
        retry_at: Instant::now(),
        attempts: 0,
    };
    let mut frame = Frame {
        width,
        height,
        ..Frame::default()
    };
    let mut ledger = CommandLedger::new();
    let mut submitted_actions = HashSet::new();
    let mut client_workspace = zess_protocol::ClientWorkspace::default();
    let mut attached_session = None;
    let mut remote_state: Option<RemoteStateCache> = None;
    let mut pages_available = false;
    let mut has_frame = false;
    let mut resync_deadline = None;
    let mut workbench = workbench::Workbench::default();
    let mut positions = workspace_view::WorkspaceViewSync::default();
    let mut interaction = 0_u64;
    let mut detach = Detach::Idle;
    let mut session_manager: Option<EmbeddedSessionMenu> = None;
    let mut effects = VecDeque::<workbench::Effect>::new();
    let mut clipboard = ClipboardActions::new();
    let mut ui = ClientUiState {
        notice: Some("Connecting to zess server...".to_owned()),
        dirty: true,
        clicks: ClickTracker::default(),
        commands: VecDeque::new(),
    };

    loop {
        if let ClientConnection::Connecting { task, attempts } = &mut connection {
            task.update(&mut page);
            if let Some(finished) = task.finish() {
                task.update(&mut page);
                let attempts = *attempts;
                let (returned_factory, result) = finished?;
                factory = Some(returned_factory);
                if page.cancelling {
                    drop(result);
                    return Ok(None);
                }
                let attempt = result.and_then(|stream| {
                    Connection::connect(
                        stream,
                        wake.clone(),
                        &client_id,
                        &files,
                        attached_session.as_ref(),
                        width,
                        height,
                    )
                });
                match attempt {
                    Ok(active) => {
                        page.progress = ConnectionProgress {
                            message: "Connected; attaching…".into(),
                            bytes: None,
                        };
                        ui.notice = None;
                        connection = ClientConnection::Attaching {
                            connection: active,
                            attachment: Attachment::AwaitingResponse(AttachKind::Retained),
                            deadline: Instant::now() + ATTACH_TIMEOUT,
                            attempts,
                        };
                    }
                    Err(error) => {
                        ui.notice = Some(format!("Connection failed: {error:#}"));
                        connection.retry_or_fail(error);
                    }
                }
                ui.dirty = true;
            }
        }
        if let ClientConnection::Disconnected { retry_at, attempts } = &connection
            && Instant::now() >= *retry_at
        {
            resync_deadline = None;
            page.reset();
            let mut connecting_factory = factory
                .take()
                .context("connection factory is unavailable")?;
            connection = ClientConnection::Connecting {
                task: ConnectionTask::start(
                    attached_session.clone(),
                    wake.clone(),
                    move |context| {
                        let mut result = connecting_factory.connect(context);
                        if let Err(error) = context.cancellation().check() {
                            result = Err(ConnectionError::non_retryable(error));
                        }
                        (connecting_factory, result)
                    },
                )?,
                attempts: attempts + 1,
            };
            ui.dirty = true;
        }
        if connection.attached() && remote_state.is_some() && resync_deadline.is_none() {
            let state = &remote_state.as_ref().unwrap().state;
            for pending in &state.client_actions {
                if ledger.operations.values().any(|operation| {
                    matches!(
                        operation.completion,
                        OperationCompletion::WorkspaceAction { .. }
                    )
                }) {
                    break;
                }
                if !submitted_actions.contains(&pending.id) {
                    if let zess_protocol::ClientActionKind::OpenPage { source } = &pending.kind {
                        workbench
                            .pages
                            .open(source.kind.as_str(), source.argument.clone());
                        ui.dirty = true;
                    }
                    let action = match &pending.kind {
                        zess_protocol::ClientActionKind::Close { buffer_id, force } => {
                            let Some(buffer) =
                                state.buffers.iter().find(|buffer| buffer.id == *buffer_id)
                            else {
                                continue;
                            };
                            let exit = if *force {
                                client_workspace.buffers == [*buffer_id]
                                    && matches!(
                                        &buffer.kind,
                                        zess_protocol::BufferKind::Text { path: None }
                                    )
                                    && !buffer.modified
                            } else {
                                workbench.is_last_document_pane(*buffer_id, state)
                            };
                            if exit {
                                if workbench.documents.has_closed_edits() {
                                    continue;
                                }
                                zess_protocol::CommandAction::ClientExit {
                                    action_id: pending.id,
                                    buffer_id: *buffer_id,
                                }
                            } else {
                                zess_protocol::CommandAction::CloseBuffer {
                                    action_id: pending.id,
                                    buffer_id: *buffer_id,
                                    replacement: client_workspace
                                        .buffers
                                        .iter()
                                        .copied()
                                        .find(|id| *id != *buffer_id),
                                    force: *force,
                                }
                            }
                        }
                        _ => zess_protocol::CommandAction::AcknowledgeClientAction {
                            action_id: pending.id,
                        },
                    };
                    let acknowledged_change =
                        matches!(action, CommandAction::AcknowledgeClientAction { .. })
                            .then(|| pending.kind.clone());
                    submitted_actions.insert(pending.id);
                    ui.commands.push_back(QueuedCommand {
                        interaction,
                        server_instance: ledger.server_instance.clone().unwrap(),
                        action,
                        completion: OperationCompletion::WorkspaceAction {
                            id: pending.id,
                            acknowledged_change,
                        },
                    });
                    break;
                }
            }
            while let Some(command) = ui.ready_command(&workbench, &ledger) {
                if ledger.server_instance.as_ref() != Some(&command.server_instance) {
                    let message = "Session changed; the queued command was not submitted";
                    command
                        .completion
                        .not_submitted(&mut workbench, command.interaction, message);
                    ui.notice = Some(message.into());
                    ui.dirty = true;
                    continue;
                }
                let request_id = ledger.request_id()?;
                let server_instance = command.server_instance;
                let message = ClientMessage::Command {
                    request_id,
                    server_instance: server_instance.clone(),
                    action: command.action,
                };
                if framing::encode(&message)?.len() > MAX_INPUT_BYTES {
                    let reason = "Command exceeds the input byte limit";
                    command
                        .completion
                        .not_submitted(&mut workbench, command.interaction, reason);
                    ui.notice = Some(reason.into());
                    ui.dirty = true;
                    continue;
                }
                if let OperationCompletion::Reload { buffer_id } = &command.completion {
                    workbench.documents.reload_submitted(*buffer_id);
                }
                ledger.operations.insert(
                    request_id,
                    PendingOperation {
                        completion: command.completion,
                        interaction: command.interaction,
                        server_instance,
                    },
                );
                connection.active_mut().unwrap().send(&message)?;
            }
        }

        let messages = match connection.active_mut().map(Connection::poll).transpose() {
            Ok(messages) => messages.unwrap_or_default(),
            Err(error) => {
                ui.notice = Some(format!("Disconnected; reconnecting: {error}"));
                connection.retry_or_fail(error);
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
                ServerMessage::AttachPending => {
                    let Some(Attachment::AwaitingResponse(kind @ AttachKind::Retained)) =
                        connection.attachment_mut()
                    else {
                        anyhow::bail!("unexpected pending zess attachment");
                    };
                    *kind = AttachKind::Pending;
                }
                ServerMessage::Attached {
                    server_instance,
                    context_epoch: epoch,
                    workspace_view,
                    documents,
                } => {
                    if ledger
                        .server_instance
                        .as_ref()
                        .is_some_and(|expected| expected != &server_instance)
                    {
                        connection = ClientConnection::Failed(anyhow::anyhow!(
                            "the original zess server is no longer available"
                        ));
                        ui.dirty = true;
                        break;
                    }
                    let metadata = AttachMetadata {
                        workspace_view,
                        server_instance,
                        epoch,
                        documents,
                    };
                    let attachment = connection
                        .attachment_mut()
                        .context("unexpected zess attachment")?;
                    let Attachment::AwaitingResponse(kind) = *attachment else {
                        anyhow::bail!("unexpected duplicate zess attachment");
                    };
                    *attachment = Attachment::AwaitingSnapshot(kind, metadata);
                    ui.dirty = true;
                }
                message @ (ServerMessage::Snapshot { .. } | ServerMessage::AttachConfirmed) => {
                    let (next_state, metadata) = match message {
                        ServerMessage::Snapshot {
                            session_id,
                            server_instance,
                            state_revision,
                            bindings,
                            state,
                        } => {
                            let unexpected_session = attached_session
                                .as_ref()
                                .or_else(|| {
                                    connection
                                        .active_mut()
                                        .and_then(|active| active.expected_session.as_ref())
                                })
                                .is_some_and(|expected| expected != &session_id);
                            let (expected_server, pending) = match connection.attachment_mut() {
                                Some(Attachment::AwaitingSnapshot(kind, metadata)) => (
                                    Some(&metadata.server_instance),
                                    matches!(kind, AttachKind::Pending),
                                ),
                                Some(_) => {
                                    anyhow::bail!("unexpected zess snapshot during attachment")
                                }
                                None => (ledger.server_instance.as_ref(), false),
                            };
                            let error = if unexpected_session {
                                Some("the original zess session is no longer available")
                            } else if expected_server
                                .is_some_and(|expected| expected != &server_instance)
                            {
                                Some("the original zess server is no longer available")
                            } else {
                                None
                            };
                            if let Some(error) = error {
                                connection = ClientConnection::Failed(anyhow::anyhow!(error));
                                ui.dirty = true;
                                break;
                            }
                            let next_state = RemoteStateCache {
                                session_id,
                                server_instance,
                                revision: state_revision,
                                state,
                            };
                            if let Err(error) = next_state.state.validate() {
                                ui.dirty = true;
                                if pending {
                                    ui.notice = Some(format!(
                                        "Could not synchronize pending session; reconnecting: {error}"
                                    ));
                                    connection.retry_or_fail(ConnectionError::retryable(
                                        anyhow::anyhow!(
                                            "Could not synchronize pending session: {error}"
                                        ),
                                    ));
                                    break;
                                }
                                if let Some(active) = connection.active_mut() {
                                    active.send(&ClientMessage::Resync {
                                        session_id: next_state.session_id,
                                        state_revision: remote_state
                                            .as_ref()
                                            .map_or(0, |state| state.revision),
                                    })?;
                                }
                                resync_deadline = Some(Instant::now() + ATTACH_TIMEOUT);
                                ui.notice = Some(format!("Synchronizing session state: {error}"));
                                continue;
                            }
                            workbench.statuslines.invalidate();
                            workbench.set_catalog(bindings);
                            let metadata = if let Some(attachment) = connection.attachment_mut() {
                                let Attachment::AwaitingSnapshot(_, metadata) = std::mem::replace(
                                    attachment,
                                    Attachment::AwaitingResponse(AttachKind::Retained),
                                ) else {
                                    unreachable!("attachment awaits its snapshot");
                                };
                                if pending {
                                    *attachment = Attachment::Confirming {
                                        metadata,
                                        snapshot: Box::new(next_state),
                                    };
                                    connection
                                        .active_mut()
                                        .unwrap()
                                        .send(&ClientMessage::ConfirmAttach)?;
                                    continue;
                                }
                                Some(metadata)
                            } else {
                                None
                            };
                            (next_state, metadata)
                        }
                        ServerMessage::AttachConfirmed => {
                            let attachment = connection
                                .attachment_mut()
                                .context("unexpected zess attachment confirmation")?;
                            let Attachment::Confirming { metadata, snapshot } = std::mem::replace(
                                attachment,
                                Attachment::AwaitingResponse(AttachKind::Retained),
                            ) else {
                                anyhow::bail!("unexpected zess attachment confirmation");
                            };
                            (*snapshot, Some(metadata))
                        }
                        _ => unreachable!(),
                    };
                    has_frame = true;
                    let resynchronized = resync_deadline.take().is_some();
                    if resynchronized {
                        workbench.statuslines.invalidate();
                    }
                    client_workspace = next_state.state.workspace.clone();
                    let keep_local_position = remote_state.as_ref().is_some_and(|previous| {
                        !workbench.detach_synchronized()
                            || !positions.is_saved(&workbench.workspace_view(&previous.state))
                    });
                    workbench.synchronize(&next_state.state);
                    remote_state = Some(next_state);
                    let Some(AttachMetadata {
                        server_instance,
                        epoch,
                        workspace_view,
                        documents,
                    }) = metadata
                    else {
                        if resynchronized && let Some(active) = connection.active_mut() {
                            for (request_id, operation) in &ledger.operations {
                                if matches!(
                                    operation.completion,
                                    OperationCompletion::OpenDocument { .. }
                                        | OperationCompletion::DocumentLocationOpened { .. }
                                        | OperationCompletion::DiscardScratch { .. }
                                        | OperationCompletion::PageCommand
                                        | OperationCompletion::Definition
                                        | OperationCompletion::PagePrompt { .. }
                                ) {
                                    active.send(&ClientMessage::QueryOperation {
                                        request_id: *request_id,
                                        server_instance: operation.server_instance.clone(),
                                    })?;
                                }
                            }
                        }
                        ui.notice = None;
                        ui.dirty = true;
                        continue;
                    };
                    let previous_epoch = workbench.pages.attach(epoch);
                    if attached_session.is_some() {
                        workbench.reconnect();
                    }
                    let state = &remote_state.as_ref().unwrap().state;
                    if (attached_session.is_none()
                        || (previous_epoch != epoch && !keep_local_position))
                        && let Some(saved) = &workspace_view
                    {
                        workbench.restore(saved, state)?;
                        if attached_session.is_none() && !files.is_empty() {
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
                    attached_session = Some(remote_state.as_ref().unwrap().session_id.clone());
                    clipboard.attach(&server_instance);
                    ledger.attach(server_instance)?;
                    connection.finish_attach();
                    let active = connection.active_mut().unwrap();
                    if let Some(message) = terminal_focus.message() {
                        active.send(&message)?;
                    }
                    active.stream.attached();
                    ui.notice = active.stream.take_attach_notice().or_else(|| {
                        if terminal_focus.is_remote() {
                            zess_text::HelixSyntaxProvider::shared()
                                .configuration_error()
                                .map(str::to_owned)
                        } else {
                            None
                        }
                    });
                    for (request_id, operation) in &ledger.operations {
                        active.send(&ClientMessage::QueryOperation {
                            request_id: *request_id,
                            server_instance: operation.server_instance.clone(),
                        })?;
                    }
                    active.send(&ClientMessage::Resize { width, height })?;
                    workbench.resize_pages(width, height);
                    ui.dirty = true;
                }
                ServerMessage::Delta {
                    session_id,
                    server_instance,
                    base_revision,
                    state_revision,
                    delta,
                } => {
                    let mut next_state = remote_state.clone();
                    let applied = resync_deadline.is_none()
                        && next_state.as_mut().is_some_and(|state| {
                            state.apply_delta(
                                &session_id,
                                &server_instance,
                                base_revision,
                                state_revision,
                                delta,
                            ) && state.state.validate().is_ok()
                        });
                    if applied {
                        workbench.synchronize(&next_state.as_ref().unwrap().state);
                        remote_state = next_state;
                        ui.dirty = true;
                    } else if resync_deadline.is_none() {
                        if let Some(active) = connection.active_mut() {
                            active.send(&ClientMessage::Resync {
                                session_id,
                                state_revision: remote_state
                                    .as_ref()
                                    .map_or(0, |state| state.revision),
                            })?;
                        }
                        resync_deadline = Some(Instant::now() + ATTACH_TIMEOUT);
                        ui.notice = Some("Synchronizing session state...".into());
                        ui.dirty = true;
                    }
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
                        Err(message) => {
                            ui.notice = Some(message);
                            ui.dirty = true;
                        }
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
                ServerMessage::CommandResult {
                    request_id,
                    server_instance,
                    result,
                } => {
                    if ledger.server_instance.as_ref() == Some(&server_instance) {
                        match result {
                            zess_protocol::OperationResult::Completed {
                                outcome:
                                    zess_protocol::CommandOutcome::DocumentOpened { .. }
                                    | zess_protocol::CommandOutcome::DocumentLocationOpened { .. }
                                    | zess_protocol::CommandOutcome::DefinitionFound { .. }
                                    | zess_protocol::CommandOutcome::ScratchDiscarded { .. }
                                    | zess_protocol::CommandOutcome::PageApplied { .. },
                                ..
                            } if resync_deadline.is_some() => {}
                            zess_protocol::OperationResult::Completed { outcome, .. } => {
                                if let Some(operation) = ledger.operations.remove(&request_id) {
                                    match operation.completion {
                                        OperationCompletion::Theme => {
                                            ui.dirty |= workbench
                                                .editor
                                                .finish_theme_preview(operation.interaction);
                                        }
                                        OperationCompletion::DiscardScratch { buffer_id } => {
                                            workbench.scratch_discard_result(buffer_id);
                                        }
                                        OperationCompletion::Reload { buffer_id } => {
                                            workbench.documents.reload_result(buffer_id);
                                        }
                                        OperationCompletion::PagePrompt {
                                            subscription_id,
                                            purpose,
                                        } => {
                                            workbench.page_prompt_result(
                                                subscription_id,
                                                &purpose,
                                                &outcome,
                                            );
                                            ui.dirty = true;
                                        }
                                        OperationCompletion::WorkspaceAction {
                                            acknowledged_change: Some(change),
                                            ..
                                        } if matches!(outcome, CommandOutcome::Applied) => {
                                            client_workspace.apply(&change);
                                        }
                                        OperationCompletion::OpenDocument { view_id } => {
                                            if let (
                                                CommandOutcome::DocumentOpened { buffer_id },
                                                Some(state),
                                            ) = (&outcome, &remote_state)
                                            {
                                                effects.extend(workbench.document_opened(
                                                    view_id,
                                                    *buffer_id,
                                                    &state.state,
                                                ));
                                                ui.dirty = true;
                                            }
                                        }
                                        OperationCompletion::DocumentLocationOpened { source } => {
                                            if operation.interaction == interaction
                                                && let (
                                                    CommandOutcome::DocumentLocationOpened {
                                                        buffer_id,
                                                        position,
                                                        version,
                                                    },
                                                    Some(state),
                                                ) = (&outcome, &remote_state)
                                            {
                                                effects.extend(
                                                    workbench.document_location_opened(
                                                        source,
                                                        *buffer_id,
                                                        *position,
                                                        *version,
                                                        &state.state,
                                                    )?,
                                                );
                                                ui.dirty = true;
                                            }
                                        }
                                        OperationCompletion::None
                                        | OperationCompletion::PageCommand
                                        | OperationCompletion::Definition
                                        | OperationCompletion::WorkspaceAction { .. } => {}
                                    }
                                    match outcome {
                                        CommandOutcome::BufferClosed {
                                            buffer_id,
                                            replacement,
                                        } => {
                                            client_workspace.buffers.retain(|id| *id != buffer_id);
                                            if !client_workspace.buffers.contains(&replacement) {
                                                client_workspace.buffers.push(replacement);
                                            }
                                            client_workspace.current = Some(replacement);
                                        }
                                        CommandOutcome::PageDocumentClosed { buffer_id } => {
                                            workbench.page_document_closed(buffer_id);
                                            ui.dirty = true;
                                        }
                                        CommandOutcome::PageApplied {
                                            page_id,
                                            subscription_id,
                                            navigation,
                                            document,
                                        } => {
                                            if let Some(state) = &remote_state
                                                && let Some(applied) = workbench.apply_page_result(
                                                    page_id,
                                                    subscription_id,
                                                    navigation,
                                                    document,
                                                    &state.state,
                                                )?
                                            {
                                                effects.extend(applied);
                                                ledger.page_acks.insert(request_id);
                                                ui.dirty = true;
                                            }
                                        }
                                        CommandOutcome::ScratchDiscarded {
                                            buffer_id,
                                            replacement,
                                        } => {
                                            if client_workspace.current == Some(buffer_id) {
                                                client_workspace.apply(&ClientActionKind::Open {
                                                    buffer_id: replacement,
                                                });
                                                client_workspace.current = Some(replacement);
                                            }
                                            client_workspace.buffers.retain(|id| *id != buffer_id);
                                        }
                                        zess_protocol::CommandOutcome::Failed { message }
                                        | zess_protocol::CommandOutcome::Message { message } => {
                                            ui.notice = Some(message);
                                            ui.dirty = true;
                                        }
                                        zess_protocol::CommandOutcome::Yanked {
                                            values,
                                            register,
                                        } => {
                                            effects.extend(workbench.yank(register, values)?);
                                            ui.dirty = true;
                                        }
                                        CommandOutcome::DefinitionFound {
                                            source_buffer_id,
                                            source_version,
                                            buffer_id,
                                            position,
                                            version,
                                        } if operation.interaction == interaction => {
                                            if let Some(state) = &remote_state {
                                                effects.extend(workbench.definition_found(
                                                    source_buffer_id,
                                                    source_version,
                                                    buffer_id,
                                                    position,
                                                    version,
                                                    &state.state,
                                                )?);
                                                ui.dirty = true;
                                            }
                                        }
                                        zess_protocol::CommandOutcome::ClientRequest {
                                            request,
                                        } if operation.interaction == interaction => {
                                            effects.extend(workbench.apply_request(
                                                request,
                                                &remote_state.as_ref().unwrap().state,
                                            )?);
                                            ui.dirty = true;
                                        }
                                        _ => {}
                                    }
                                }
                                // A reconnect can resend a result if its earlier ACK was lost.
                                if !ledger.page_acks.contains(&request_id)
                                    && let Some(active) = connection.active_mut()
                                {
                                    active.send(&ClientMessage::ResultAck {
                                        request_id,
                                        server_instance,
                                    })?;
                                }
                            }
                            zess_protocol::OperationResult::Unknown => {
                                if let Some(operation) = ledger.operations.remove(&request_id) {
                                    let reason = "The previous operation's outcome is unknown; check the remote state before retrying";
                                    match operation.completion {
                                        OperationCompletion::Theme => {
                                            workbench
                                                .editor
                                                .finish_theme_preview(operation.interaction);
                                        }
                                        OperationCompletion::DiscardScratch { buffer_id } => {
                                            workbench.scratch_discard_result(buffer_id);
                                        }
                                        OperationCompletion::Reload { buffer_id } => {
                                            workbench.documents.reload_result(buffer_id);
                                        }
                                        OperationCompletion::WorkspaceAction { id, .. } => {
                                            submitted_actions.remove(&id);
                                        }
                                        OperationCompletion::PagePrompt {
                                            subscription_id,
                                            purpose,
                                        } => {
                                            workbench.page_prompt_result(
                                                subscription_id,
                                                &purpose,
                                                &CommandOutcome::Failed {
                                                    message: reason.into(),
                                                },
                                            );
                                        }
                                        OperationCompletion::None
                                        | OperationCompletion::PageCommand
                                        | OperationCompletion::Definition
                                        | OperationCompletion::OpenDocument { .. }
                                        | OperationCompletion::DocumentLocationOpened { .. } => {}
                                    }
                                    ui.notice = Some(reason.into());
                                    ui.dirty = true;
                                }
                            }
                            zess_protocol::OperationResult::Pending => {}
                        }
                    }
                }
                ServerMessage::Detached { disposition } => {
                    if disposition == zess_protocol::ClientExitDisposition::Stopping {
                        connection
                            .active_mut()
                            .context("server exit has no connection")?
                            .wait_for_server_exit()?;
                    }
                    return Ok(detach.into_next_session());
                }
                ServerMessage::ClipboardWrite { text }
                | ServerMessage::ClipboardWritePrimary { text } => {
                    clipboard.copy(primary_write, text);
                }
                ServerMessage::ClipboardRead { id, primary } => {
                    if connection.attached()
                        && let Some(instance) = &ledger.server_instance
                    {
                        clipboard.read(instance.clone(), id, primary);
                    }
                }
                ServerMessage::Rejected { reason } => {
                    connection = ClientConnection::Failed(anyhow::anyhow!(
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
        let read_idle = connection.active_mut().is_some_and(|active| {
            active
                .last_read
                .is_none_or(|last_read| now >= last_read + ATTACH_TIMEOUT)
        });
        if let ClientConnection::Attaching { deadline, .. } = connection
            && now >= deadline
            && read_idle
        {
            let error = anyhow::anyhow!("Timed out waiting for server attachment");
            ui.notice = Some(error.to_string());
            connection.retry_or_fail(ConnectionError::retryable(error));
            ui.dirty = true;
        } else if read_idle && resync_deadline.is_some_and(|deadline| now >= deadline) {
            ui.notice = Some("Timed out synchronizing session state; reconnecting".into());
            connection.retry_or_fail(ConnectionError::retryable(anyhow::anyhow!(
                "Timed out synchronizing session state"
            )));
            resync_deadline = None;
            ui.dirty = true;
        }
        if let Some(notice) = clipboard.poll(provider, terminal.writer(), &mut connection)? {
            ui.notice = Some(notice);
            ui.dirty = true;
        }

        let synchronized =
            connection.attached() && remote_state.is_some() && resync_deadline.is_none();
        if pages_available != synchronized {
            workbench.set_pages_available(synchronized);
            if !synchronized {
                workbench.editor.clear_pending_theme_preview();
            }
            pages_available = synchronized;
        }
        let editing = attached_session.is_some()
            && remote_state.is_some()
            && !page.needs_attention()
            && !matches!(connection, ClientConnection::Failed(_));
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
                        if let Some(name) = requested_theme(&action) {
                            workbench.editor.hold_theme_preview(interaction, name);
                        }
                        ui.commands.push_back(QueuedCommand {
                            interaction,
                            server_instance: ledger
                                .server_instance
                                .clone()
                                .context("command before attach")?,
                            action,
                            completion,
                        });
                    } else {
                        let reason = "Workspace unavailable; command was not submitted";
                        completion.not_submitted(&mut workbench, interaction, reason);
                        ui.notice = Some(reason.into());
                    }
                }
                workbench::Effect::OpenDocument { .. }
                | workbench::Effect::OpenComparisonSource { .. }
                | workbench::Effect::OpenFileReferences { .. }
                    if !synchronized =>
                {
                    ui.notice = Some("Workspace unavailable; command was not submitted".into());
                }
                workbench::Effect::OpenDocument { view_id, path } => {
                    ui.commands.push_back(QueuedCommand {
                        interaction,
                        server_instance: ledger
                            .server_instance
                            .clone()
                            .context("command before attach")?,
                        action: CommandAction::OpenDocument { path },
                        completion: OperationCompletion::OpenDocument { view_id },
                    });
                }
                workbench::Effect::OpenComparisonSource { source, path, line } => {
                    ui.commands.push_back(QueuedCommand {
                        interaction,
                        server_instance: ledger
                            .server_instance
                            .clone()
                            .context("command before attach")?,
                        action: CommandAction::OpenComparisonSource {
                            source_buffer_id: source.buffer_id,
                            path,
                            line,
                        },
                        completion: OperationCompletion::DocumentLocationOpened { source },
                    });
                }
                workbench::Effect::OpenFileReferences {
                    source,
                    source_path,
                    references,
                } => {
                    ui.commands.push_back(QueuedCommand {
                        interaction,
                        server_instance: ledger
                            .server_instance
                            .clone()
                            .context("command before attach")?,
                        action: CommandAction::OpenFileReferences {
                            source_path,
                            references,
                        },
                        completion: OperationCompletion::DocumentLocationOpened { source },
                    });
                }
                workbench::Effect::ClipboardRead { id, primary } => {
                    clipboard.read_for_editor(id, primary)
                }
                workbench::Effect::ClipboardWrite { primary, text } => {
                    clipboard.copy(primary, text)
                }
                workbench::Effect::Notice(message) => ui.notice = Some(message),
                workbench::Effect::OpenSessionManager => {
                    if !detach.requested()
                        && let Some(state) = &remote_state
                    {
                        match launcher.context("Session Manager is unavailable").and_then(
                            |launcher| {
                                launcher.open(
                                    &state.session_id,
                                    &state.state.workspace_root,
                                    factory
                                        .as_ref()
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
                            Err(error) => ui.notice = Some(format!("{error:#}")),
                        }
                    }
                }
            }
            ui.dirty = true;
        }
        if synchronized {
            let active = connection.active_mut().unwrap();
            for request in workbench.documents.requests() {
                active.send(&ClientMessage::Document(request))?;
            }
            for request in workbench.statuslines.requests() {
                active.send(&request)?;
            }
            if let Some(interest) = workbench.pages.cache_interest() {
                active.send(&interest)?;
            }
            for message in workbench
                .pages
                .take_ready_requests(workbench.documents.workspace_command_ready())
            {
                active.send(&message)?;
            }
            let saved = workbench.workspace_view_ready()
                && workbench.detach_synchronized()
                && positions.synchronize(
                    workbench.workspace_view(&remote_state.as_ref().unwrap().state),
                    active,
                )?;
            if saved {
                for request_id in ledger.page_acks.drain() {
                    active.send(&ClientMessage::ResultAck {
                        request_id,
                        server_instance: ledger.server_instance.clone().unwrap(),
                    })?;
                }
            }
            let ready_to_detach = saved
                && ledger.operations.is_empty()
                && ui.commands.is_empty()
                && clipboard.is_idle();
            if let Some(notice) = detach.send_if_ready(
                active,
                &workbench,
                &remote_state.as_ref().unwrap().state,
                ready_to_detach,
            )? {
                ui.notice = Some(notice);
                ui.dirty = true;
            }
        }
        ui.dirty |= workbench.poll_syntax() || workbench.statuslines.loading_due(now);
        if let (Some(manager), Some(remote)) = (&mut session_manager, &remote_state) {
            manager.render(
                terminal,
                &remote.state,
                (width, height),
                ui.notice.as_deref(),
                &mut presented,
            )?;
        } else if ui.dirty || !connection.attached() {
            if editing {
                frame = workbench.render(&remote_state.as_ref().unwrap().state, width, height)?;
            }
            terminal.set_mouse_capture(frame.mouse_enabled && editing && !detach.requested())?;
            if !terminal.mouse_capture() {
                ui.clicks = ClickTracker::default();
            }
            let notice = ui
                .notice
                .as_ref()
                .filter(|_| {
                    !editing
                        || detach.requested()
                        || (!workbench.editor.external_prompt()
                            && (synchronized || !workbench.editor.prompt_active()))
                })
                .map(|message| {
                    if editing {
                        message.clone()
                    } else {
                        format!("Esc/Ctrl-c exit | {message}")
                    }
                });
            let (width, height) = terminal.size().unwrap_or((frame.width, frame.height));
            if editing {
                render(
                    terminal.writer(),
                    &frame,
                    width,
                    height,
                    notice.as_deref(),
                    &mut presented,
                )?;
            } else if show_initial_progress
                || has_frame
                || matches!(connection, ClientConnection::Failed(_))
            {
                if let ClientConnection::Failed(error) = &connection {
                    page.failed = true;
                    page.progress = ConnectionProgress {
                        message: format!("{error:#}"),
                        bytes: None,
                    };
                } else if matches!(connection, ClientConnection::Disconnected { .. })
                    && let Some(message) = &ui.notice
                {
                    page.progress = ConnectionProgress {
                        message: message.clone(),
                        bytes: None,
                    };
                }
                let panel = page.frame(width, height, has_frame.then_some(&frame));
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
                ui.notice = None;
            }
            match manager.event(event, &mut ui.clicks, (width, height), scroll_lines) {
                Ok(SessionMenuAction::Continue | SessionMenuAction::Prompt { .. }) => {}
                Ok(SessionMenuAction::Close) => session_manager = None,
                Ok(SessionMenuAction::Switch(factory)) => {
                    let state = &remote_state.as_ref().unwrap().state;
                    let notice = if let Some(notice) = workbench.leave_notice(state) {
                        notice
                    } else {
                        session_manager = None;
                        detach = Detach::Waiting(Some(factory));
                        "Synchronizing before switching sessions…".into()
                    };
                    ui.notice = Some(notice);
                }
                Err(error) => {
                    ui.notice = Some(format!("{error:#}"));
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
                if let ClientConnection::Connecting { task, .. } = &connection {
                    page.cancel();
                    task.cancel();
                    ui.dirty = true;
                } else {
                    return if let ClientConnection::Failed(error) = connection {
                        Err(error)
                    } else {
                        Ok(None)
                    };
                }
                continue;
            }
            if page.cancelling {
                continue;
            }
            if matches!(connection, ClientConnection::Failed(_))
                && matches!(&event, Event::Key(key) if key.kind != KeyEventKind::Release && key.code == KeyCode::Char('r'))
            {
                page.reset();
                connection = ClientConnection::Disconnected {
                    retry_at: Instant::now(),
                    attempts: 0,
                };
                continue;
            }
            if page.event(&event) {
                ui.dirty = true;
                continue;
            }
        }
        if synchronized && new_input && ui.notice.take().is_some() {
            ui.dirty = true;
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
        if !editing || matches!(detach, Detach::Sent(_)) {
            continue;
        }
        let state = &remote_state.as_ref().unwrap().state;
        let result = match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                if key.code == KeyCode::Char('z') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    let notice = if let Some(notice) = workbench.leave_notice(state) {
                        notice
                    } else {
                        if !detach.requested() {
                            detach = Detach::Waiting(None);
                        }
                        "Synchronizing before detach…".into()
                    };
                    ui.notice = Some(notice);
                    Ok(Vec::new())
                } else if detach.requested() && key.code == KeyCode::Esc {
                    detach = Detach::Idle;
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
        interaction = interaction.wrapping_add(1);
        workbench.cancel_document_jump();
        match result {
            Ok(next) => {
                for effect in next {
                    if !synchronized && let workbench::Effect::Command(action) = &effect {
                        if let Some(exit) = OfflineExit::for_action(action, &workbench, state) {
                            if let Some(notice) = workbench.offline_leave_notice(state) {
                                ui.notice = Some(notice);
                            } else if !ui.commands.is_empty() || !ledger.operations.is_empty() {
                                ui.notice = Some(
                                    "Workspace unavailable; reconnect to resolve pending commands before leaving"
                                        .into(),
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
                            interaction,
                            reason,
                        );
                        ui.notice = Some(reason.into());
                    } else {
                        effects.push_back(effect);
                    }
                }
            }
            Err(error) => ui.notice = Some(format!("{error:#}")),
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

fn clip_to_width(text: &str, maximum: usize) -> (&str, usize) {
    let (bytes, columns) = fitting_prefix(std::iter::once(text), maximum);
    (&text[..bytes], columns)
}

impl TerminalFooter {
    fn new(frame: &Frame, width: u16, on_prompt: bool, notice: Option<&str>) -> Self {
        let style = frame.styles.get("status").cloned();
        if let Some(notice) = notice {
            return Self {
                left: clip_to_width(&sanitize(notice), usize::from(width))
                    .0
                    .to_owned(),
                right: None,
                style,
            };
        }

        let prompt = sanitize(&frame.prompt);
        if on_prompt {
            return Self {
                left: clip_to_width(&prompt, usize::from(width.saturating_sub(1)))
                    .0
                    .to_owned(),
                right: None,
                style,
            };
        }

        let (pending, pending_width) = clip_to_width(&prompt, usize::from(width));
        let right = (pending_width > 0).then(|| (width - pending_width as u16, pending.to_owned()));
        let message_width = right
            .as_ref()
            .map_or(width, |(column, _)| column.saturating_sub(1));
        Self {
            left: clip_to_width(&sanitize(&frame.status), usize::from(message_width))
                .0
                .to_owned(),
            right,
            style,
        }
    }
}

fn render(
    stdout: &mut impl Write,
    frame: &Frame,
    width: u16,
    height: u16,
    notice: Option<&str>,
    presented: &mut Option<PresentedFrame>,
) -> Result<()> {
    let mut previous = presented.take().filter(|old| old.size == (width, height));
    let mut body = previous
        .as_mut()
        .map(|old| std::mem::take(&mut old.body))
        .unwrap_or_default();
    let on_prompt = frame
        .cursor
        .is_some_and(|(_, y)| y == frame.height.saturating_sub(1));
    let footer = TerminalFooter::new(frame, width, on_prompt, notice);
    let same_footer = previous.as_ref().is_some_and(|old| old.footer == footer);

    stdout
        .sync_update(|mut stdout| {
            body.write(
                &mut stdout,
                &frame.rows,
                &frame.styles,
                (width, height.saturating_sub(1)),
            )?;

            if height > 0 && !same_footer {
                queue!(
                    stdout,
                    MoveTo(0, height - 1),
                    SetAttribute(Attribute::Reset),
                    ResetColor,
                    Clear(ClearType::CurrentLine)
                )?;
                if let Some(style) = &footer.style {
                    style::apply(&mut stdout, style)?;
                }
                queue!(stdout, Print(&footer.left))?;
                if footer.style.is_some() {
                    let end = footer.right.as_ref().map_or(width, |(column, _)| *column);
                    let padding =
                        usize::from(end) - clip_to_width(&footer.left, usize::from(end)).1;
                    queue!(stdout, Print(" ".repeat(padding)))?;
                }
                if let Some((column, pending)) = &footer.right {
                    queue!(stdout, MoveTo(*column, height - 1), Print(pending))?;
                }
                if footer.style.is_some() {
                    queue!(stdout, SetAttribute(Attribute::Reset), ResetColor)?;
                }
            }

            if let Some((x, y)) = frame.cursor.filter(|_| notice.is_none()) {
                if width > 0 && height > 0 {
                    let x = x.min(width - 1);
                    let y = if on_prompt {
                        height - 1
                    } else {
                        y.min(height.saturating_sub(2))
                    };
                    let style = match frame.cursor_shape {
                        CursorShape::Block => SetCursorStyle::SteadyBlock,
                        CursorShape::Bar => SetCursorStyle::SteadyBar,
                        CursorShape::Underline => SetCursorStyle::SteadyUnderScore,
                    };
                    queue!(stdout, style, MoveTo(x, y), Show)?;
                } else {
                    queue!(stdout, Hide)?;
                }
            } else {
                queue!(stdout, Hide)?;
            }

            queue!(stdout, SetAttribute(Attribute::Reset), ResetColor)?;
            Ok::<_, anyhow::Error>(())
        })
        .context("flush terminal frame")??;

    *presented = Some(PresentedFrame {
        size: (width, height),
        body,
        footer,
    });
    Ok(())
}
