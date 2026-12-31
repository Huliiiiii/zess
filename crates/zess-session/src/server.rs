use std::{
    collections::{HashMap, VecDeque},
    io::{ErrorKind, Read, Write},
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use zess_ipc::{Interest, Listener, LocalIpc, ReadEvents, Readiness, SocketPath, Stream, framing};
use zess_platform::{NativePlatform, Platform};
use zess_plugin::RestartTarget;
use zess_protocol::{
    ClientMessage, CommandAction, CommandOutcome, CommandTarget, MAX_INPUT_BYTES,
    MAX_MESSAGE_BYTES, OperationResult, RequestId, RestartPlan, ServerInstanceId, ServerMessage,
    SessionDelta, SessionId, SessionSnapshot, VersionInfo, resource::ResourceCacheInvalidation,
    workspace_view::WorkspaceView,
};

use crate::Session;

mod documents;
mod operations;
mod plugin;
mod terminals;
#[cfg(all(test, unix))]
mod tests;

use operations::OperationTable;
use terminals::Terminals;

enum ConnectionRole {
    AwaitHello {
        accepted: Instant,
    },
    Unidentified {
        accepted: Instant,
    },
    Plugin(plugin::Call),
    Attached {
        client: String,
    },
    ConfirmingAttach {
        client: String,
    },
    RestartingClient {
        client: String,
        deadline: Instant,
    },
    Closing {
        client: Option<String>,
        deadline: Instant,
    },
}

impl ConnectionRole {
    fn closing(client: Option<String>) -> Self {
        Self::Closing {
            client,
            deadline: Instant::now() + DRAIN_TIMEOUT,
        }
    }

    const fn client(&self) -> Option<&String> {
        match self {
            Self::Attached { client }
            | Self::ConfirmingAttach { client }
            | Self::RestartingClient { client, .. } => Some(client),
            Self::Closing { client, .. } => client.as_ref(),
            Self::Unidentified { .. } | Self::AwaitHello { .. } | Self::Plugin(_) => None,
        }
    }

    const fn attached(&self) -> bool {
        matches!(self, Self::Attached { .. } | Self::ConfirmingAttach { .. })
    }

    const fn receives_messages(&self) -> bool {
        matches!(
            self,
            Self::AwaitHello { .. } | Self::Unidentified { .. } | Self::Attached { .. }
        )
    }
}

enum ServerState {
    Running,
    Draining { deadline: Instant },
    Stopped,
}

impl ServerState {
    fn drain(&mut self, connections: &mut Vec<Connection>) {
        let Self::Draining { deadline } = self else {
            return;
        };
        connections
            .retain_mut(|connection| connection.flush().is_ok() && !connection.output.is_empty());
        if connections.is_empty() || Instant::now() >= *deadline {
            connections.clear();
            *self = Self::Stopped;
        }
    }
}

const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const FIRST_ATTACH_TIMEOUT: Duration = Duration::from_secs(15);
const SESSION_POLL_INTERVAL: Duration = Duration::from_millis(8);

enum TerminalFocus {
    Unknown,
    Focused { generation: u64, refresh: bool },
    Unfocused { generation: u64 },
}

impl TerminalFocus {
    const fn generation(&self) -> Option<u64> {
        match *self {
            Self::Unknown => None,
            Self::Focused { generation, .. } | Self::Unfocused { generation } => Some(generation),
        }
    }

    const fn suspended(&self) -> bool {
        matches!(self, Self::Unfocused { .. })
    }

    fn take_refresh(&mut self) -> bool {
        match self {
            Self::Focused { refresh, .. } => std::mem::take(refresh),
            _ => false,
        }
    }
}

struct Connection {
    read_events: Option<ReadEvents>,
    stream: Stream,
    input: framing::Decoder,
    message_stream: zess_protocol::chunks::MessageStream,
    output: VecDeque<Vec<u8>>,
    written: usize,
    role: ConnectionRole,
    terminal_focus: TerminalFocus,
    claimed_pending_session: bool,
    subscribed_documents: HashMap<u64, documents::DocumentState>,
    document_stream: zess_protocol::document::DocumentStream,
    eof: bool,
    last_clipboard_read: Option<u64>,
}

impl Connection {
    fn new(stream: Stream, readiness: &Readiness) -> Result<Self> {
        stream.set_nonblocking(true)?;
        let read_events = readiness.reader(&stream)?;
        Ok(Self {
            read_events,
            stream,
            input: framing::Decoder::default(),
            message_stream: zess_protocol::chunks::MessageStream::default(),
            output: VecDeque::new(),
            written: 0,
            role: ConnectionRole::AwaitHello {
                accepted: Instant::now(),
            },
            terminal_focus: TerminalFocus::Unknown,
            claimed_pending_session: false,
            subscribed_documents: HashMap::new(),
            document_stream: zess_protocol::document::DocumentStream::default(),
            eof: false,
            last_clipboard_read: None,
        })
    }

    fn detach_resources(
        &self,
        session: &mut Session,
        workspace_view: Option<&WorkspaceView>,
        awaiting_delivery: impl Fn(u64) -> bool,
    ) {
        if self.role.client().is_some() {
            session.detach_language_requests();
            session.detach_resources(workspace_view, |id| {
                self.owns_page_document(id, workspace_view) || awaiting_delivery(id)
            });
        }
    }

    fn owns_page_document(&self, id: u64, workspace_view: Option<&WorkspaceView>) -> bool {
        self.subscribed_documents.contains_key(&id)
            || workspace_view.is_some_and(|view| {
                view.page_document
                    .is_some_and(|layer| layer.buffer_id == id)
                    || view.stack_documents().any(|buffer| buffer == id)
            })
    }

    fn close_after_flush(&mut self) {
        self.role = ConnectionRole::closing(self.role.client().cloned());
    }

    fn reject(&mut self, reason: &str) -> Result<()> {
        self.send(&ServerMessage::Rejected {
            reason: reason.into(),
        })?;
        self.close_after_flush();
        Ok(())
    }

    fn send(&mut self, message: &ServerMessage) -> Result<()> {
        let bytes = framing::encode(message)?;
        if matches!(
            message,
            ServerMessage::ClipboardWrite { .. } | ServerMessage::ClipboardWritePrimary { .. }
        ) && bytes.len() > MAX_MESSAGE_BYTES
        {
            bail!("selection exceeds the clipboard message limit ({MAX_MESSAGE_BYTES} bytes)");
        }
        if bytes.len() > MAX_MESSAGE_BYTES && message.can_chunk() {
            let json = std::str::from_utf8(&bytes)?;
            for (part, last) in zess_protocol::chunks::json_parts(json, MAX_MESSAGE_BYTES) {
                self.output
                    .push_back(framing::encode(&ServerMessage::Chunk {
                        json: part.to_owned(),
                        last,
                    })?);
            }
        } else {
            self.output.push_back(bytes);
        }
        Ok(())
    }

    fn supersede(&mut self) -> Result<()> {
        self.send(&ServerMessage::Rejected {
            reason: "this terminal reconnected on a new connection".into(),
        })?;
        self.role = ConnectionRole::closing(None);
        Ok(())
    }

    fn send_clipboard_effects(&mut self, session: &mut Session) -> Result<bool> {
        let copied = session
            .flush_clipboard_writes(|text| self.send(&ServerMessage::ClipboardWrite { text }));
        let primary_copied = session.flush_primary_clipboard_writes(|text| {
            self.send(&ServerMessage::ClipboardWritePrimary { text })
        });
        if let Some((id, primary)) = session.clipboard_request()
            && self.last_clipboard_read != Some(id)
        {
            self.send(&ServerMessage::ClipboardRead { id, primary })?;
            self.last_clipboard_read = Some(id);
        }
        Ok(copied || primary_copied)
    }

    fn flush(&mut self) -> Result<bool> {
        let mut advanced = false;
        while let Some(bytes) = self.output.front() {
            match self.stream.write(&bytes[self.written..]) {
                Ok(0) => bail!("client closed"),
                Ok(count) => {
                    advanced = true;
                    self.written += count;
                    if self.written == bytes.len() {
                        self.output.pop_front();
                        self.written = 0;
                    }
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(advanced)
    }

    fn receive(&mut self) -> Result<Vec<ClientMessage>> {
        let mut messages = Vec::new();
        let mut bytes = [0; 8192];
        let input: &mut dyn Read = match &mut self.read_events {
            Some(events) => events,
            None => &mut self.stream,
        };
        loop {
            match input.read(&mut bytes) {
                Ok(0) => {
                    self.eof = true;
                    break;
                }
                Ok(count) => {
                    for fragment in bytes[..count].split_inclusive(|byte| *byte == b'\n') {
                        if let Some(message) =
                            self.input.decode_fragment(fragment, MAX_INPUT_BYTES)?
                        {
                            if let ClientMessage::Document(request) = message {
                                if let Some(request) = self.document_stream.request(request)? {
                                    anyhow::ensure!(
                                        !matches!(
                                            request,
                                            zess_protocol::document::DocumentRequest::Chunk { .. }
                                        ),
                                        "nested document message"
                                    );
                                    messages.push(ClientMessage::Document(request));
                                }
                            } else {
                                messages.push(message);
                            }
                        }
                    }
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(messages)
    }
}

fn wait_for_io(
    readiness: &Readiness,
    listener: Option<&Listener>,
    connections: &[Connection],
) -> Result<()> {
    readiness.wait(
        listener,
        connections.iter().map(|connection| {
            (
                &connection.stream,
                Interest {
                    readable: listener.is_some() && connection.role.receives_messages(),
                    writable: !connection.output.is_empty(),
                },
            )
        }),
        SESSION_POLL_INTERVAL,
    )?;
    Ok(())
}

fn publish_resources(session: &mut Session, connection: Option<&mut Connection>) -> Result<()> {
    if let Some(connection) = connection {
        let suspended = connection.terminal_focus.suspended();
        let focus_generation = connection.terminal_focus.generation();
        for (replaceable, update) in session.take_resource_publications(suspended) {
            let message = if let Some(focus_generation) = focus_generation {
                ServerMessage::ResourceForFocusGeneration {
                    focus_generation,
                    replaceable,
                    update,
                }
            } else {
                ServerMessage::Resource { update }
            };
            connection.send(&message)?;
        }
        let invalidated = session.take_resource_invalidations();
        let mut changed = Vec::new();
        let mut evicted = Vec::new();
        for (reason, entry) in invalidated {
            match reason {
                ResourceCacheInvalidation::Changed => changed.push(entry),
                ResourceCacheInvalidation::Evicted => evicted.push(entry),
            }
        }
        for (reason, entries) in [
            (ResourceCacheInvalidation::Changed, changed),
            (ResourceCacheInvalidation::Evicted, evicted),
        ] {
            if !entries.is_empty() {
                connection.send(&ServerMessage::ResourceCacheInvalidated { entries, reason })?;
            }
        }
    } else {
        drop(session.take_resource_publications(true));
        session.take_resource_invalidations();
    }
    Ok(())
}

struct PublishedState {
    session_id: SessionId,
    server_instance: ServerInstanceId,
    revision: u64,
    semantic: SessionSnapshot,
}

impl PublishedState {
    fn new(session: &mut Session, server_instance: ServerInstanceId) -> Self {
        Self {
            session_id: SessionId(format!("session-{}", server_instance.0)),
            server_instance,
            revision: 1,
            semantic: session.snapshot(),
        }
    }

    fn snapshot(&self, session: &Session) -> ServerMessage {
        ServerMessage::Snapshot {
            session_id: self.session_id.clone(),
            server_instance: self.server_instance.clone(),
            state_revision: self.revision,
            state: self.semantic.clone(),
            bindings: session.binding_catalog(),
        }
    }

    fn refresh(&mut self, session: &mut Session) -> Option<ServerMessage> {
        let semantic = session.snapshot();
        if self.semantic == semantic {
            return None;
        }
        let base_revision = self.revision;
        self.revision += 1;
        let delta = SessionDelta::between(&self.semantic, &semantic);
        self.semantic = semantic;
        Some(ServerMessage::Delta {
            session_id: self.session_id.clone(),
            server_instance: self.server_instance.clone(),
            base_revision,
            state_revision: self.revision,
            delta,
        })
    }

    fn publish(&mut self, session: &mut Session, connection: &mut Connection) -> Result<()> {
        if let Some(message) = self.refresh(session) {
            connection.send(&message)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub enum SessionLifetime {
    Retained,
    Pending,
}

struct PendingSession {
    deadline: Instant,
    claimed: bool,
}

enum MessageOutcome {
    Handled,
    Ignored,
    EndBatch,
    Disconnect,
}

fn has_attached_connection(earlier: &[Connection], later: &[Connection]) -> bool {
    earlier
        .iter()
        .chain(later.iter())
        .any(|connection| connection.role.attached())
}

type StartupNotification<'a> = &'a mut dyn FnMut(ServerMessage) -> Result<()>;
pub struct RestartSpec<'a> {
    pub handoff: &'a Path,
    pub workspace: &'a Path,
    pub config: Option<&'a Path>,
    pub name: Option<&'a str>,
    pub endpoint: &'a SocketPath,
    pub protocol_version: u32,
    pub program: Option<&'a Path>,
}

type RestartSession = fn(RestartSpec<'_>) -> Result<SessionId>;

#[derive(Default)]
pub struct ServerCallbacks<'a> {
    pub on_prepared: Option<StartupNotification<'a>>,
    pub on_ready: Option<StartupNotification<'a>>,
    pub restart: Option<RestartSession>,
}

pub fn restore_restart(session: &mut Session, file: &std::fs::File) -> Result<()> {
    let workspace = serde_json::from_reader(std::io::BufReader::new(file))
        .context("decode restart workspace")?;
    session.restored_view = session.restore_workspace(workspace)?;
    Ok(())
}

struct SessionServer<'a> {
    terminals: Terminals,
    document_operations: documents::DocumentOperations,
    operations: OperationTable,
    published: PublishedState,
    version: VersionInfo,
    process_id: u32,
    state: ServerState,
    pending: Option<PendingSession>,
    readiness: Readiness,
    socket: &'a SocketPath,
    restart_session: Option<RestartSession>,
    session: Session,
}

impl<'a> SessionServer<'a> {
    fn new(
        mut session: Session,
        socket: &'a SocketPath,
        restart_session: Option<RestartSession>,
        platform: &dyn Platform,
        lifetime: SessionLifetime,
    ) -> Result<Self> {
        let pending = match lifetime {
            SessionLifetime::Retained => None,
            SessionLifetime::Pending => Some(PendingSession {
                deadline: Instant::now() + FIRST_ATTACH_TIMEOUT,
                claimed: false,
            }),
        };
        let version = VersionInfo::new(zess_build::version());
        let process_id = platform.process_id();
        let server_instance = ServerInstanceId(format!(
            "{}-{}",
            process_id,
            platform
                .system_time()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        let published = PublishedState::new(&mut session, server_instance);
        let context_epoch = u64::try_from(
            platform
                .system_time()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos(),
        )
        .context("session context epoch exceeds the protocol range")?;
        let terminals = Terminals::new(&session, context_epoch);
        Ok(Self {
            terminals,
            document_operations: documents::DocumentOperations::default(),
            operations: OperationTable::default(),
            published,
            version,
            process_id,
            state: ServerState::Running,
            pending,
            readiness: Readiness::default(),
            socket,
            restart_session,
            session,
        })
    }

    fn status(&self, attached: bool) -> ServerMessage {
        ServerMessage::Status {
            version: self.version.clone(),
            session_id: self.published.session_id.clone(),
            name: self.session.name().map(str::to_owned),
            server_instance: self.published.server_instance.clone(),
            state_revision: self.published.revision,
            pid: self.process_id,
            workspace: self.session.workspace().to_string_lossy().into_owned(),
            attached,
            modified: self.session.modified() || self.terminals.draft_owners().next().is_some(),
            pending: self.pending.is_some(),
            stop_for_replacement: true,
            prepare_restart: self.restart_session.is_some(),
        }
    }

    fn run(&mut self, listener: &Listener) -> Result<()> {
        let mut connections = Vec::<Connection>::new();
        loop {
            match self.state {
                ServerState::Running => {}
                ServerState::Draining { .. } => {
                    self.state.drain(&mut connections);
                    if !connections.is_empty() {
                        wait_for_io(&self.readiness, None, &connections)?;
                    }
                    continue;
                }
                ServerState::Stopped => break,
            }
            if self
                .pending
                .as_ref()
                .is_some_and(|pending| Instant::now() >= pending.deadline)
            {
                break;
            }

            let mut wait_for_connection = connections.is_empty();
            loop {
                let accepted = if std::mem::take(&mut wait_for_connection) {
                    listener.accept_timeout(SESSION_POLL_INTERVAL)
                } else {
                    listener.accept()
                };
                match accepted {
                    Ok(stream) => connections.push(Connection::new(stream, &self.readiness)?),
                    Err(error)
                        if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                    {
                        break;
                    }
                    Err(error) if error.kind() == ErrorKind::Interrupted => {}
                    Err(error) => return Err(error.into()),
                }
            }

            let mut refresh_documents = false;
            let mut index = 0;
            while index < connections.len() {
                let (earlier, remaining) = connections.split_at_mut(index);
                let (connection, later) = remaining
                    .split_first_mut()
                    .expect("the current index should identify an active connection");
                let disconnected =
                    self.process_connection(connection, earlier, later, &mut refresh_documents)?;
                if disconnected {
                    if self.pending.is_some() && connection.claimed_pending_session {
                        return Ok(());
                    }
                    let connection = connections.remove(index);
                    refresh_documents |= self.terminals.disconnect(
                        connection,
                        &mut self.session,
                        &self.operations,
                        &connections,
                    );
                } else {
                    index += 1;
                }
                if matches!(self.state, ServerState::Draining { .. }) {
                    break;
                }
            }

            if self.session.exiting() || matches!(self.state, ServerState::Draining { .. }) {
                for connection in &mut connections {
                    if matches!(
                        connection.role,
                        ConnectionRole::Attached { .. } | ConnectionRole::Unidentified { .. }
                    ) {
                        let _ = connection.send(&ServerMessage::Exited);
                    }
                    connection.close_after_flush();
                }
                self.start_draining();
                continue;
            }
            if self.pending.is_none() {
                self.terminals.publish_updates(
                    &mut self.session,
                    &mut connections,
                    &mut self.operations,
                    refresh_documents,
                )?;
                self.document_operations
                    .poll_stages(&mut self.session, &mut connections)?;
            }
            if !connections.is_empty() {
                wait_for_io(&self.readiness, Some(listener), &connections)?;
            }
        }
        Ok(())
    }

    fn start_draining(&mut self) {
        self.state = ServerState::Draining {
            deadline: Instant::now() + DRAIN_TIMEOUT,
        };
    }

    fn process_connection(
        &mut self,
        connection: &mut Connection,
        earlier: &mut [Connection],
        later: &mut [Connection],
        refresh_documents: &mut bool,
    ) -> Result<bool> {
        if let ConnectionRole::Plugin(call) = &connection.role {
            return Ok(call.poll(&mut self.session));
        }
        let messages = if connection.role.receives_messages() {
            connection.receive()
        } else {
            Ok(Vec::new())
        };
        let mut disconnected = messages.is_err();
        if let Ok(messages) = messages {
            for message in messages {
                let message = match message {
                    ClientMessage::Chunk { json, last }
                        if matches!(connection.role, ConnectionRole::Attached { .. }) =>
                    {
                        match connection.message_stream.client(json, last) {
                            Ok(Some(message)) => message,
                            Ok(None) => continue,
                            Err(_) => {
                                disconnected = true;
                                break;
                            }
                        }
                    }
                    message => message,
                };
                match self.handle_message(connection, earlier, later, message, refresh_documents)? {
                    MessageOutcome::Handled => {}
                    MessageOutcome::Ignored => continue,
                    MessageOutcome::EndBatch => break,
                    MessageOutcome::Disconnect => {
                        disconnected = true;
                        break;
                    }
                }
                if self.pending.is_none()
                    && matches!(connection.role, ConnectionRole::Attached { .. })
                {
                    connection.send_clipboard_effects(&mut self.session)?;
                    connection.publish_documents(&mut self.session)?;
                }
                if self.session.exiting() || matches!(self.state, ServerState::Draining { .. }) {
                    break;
                }
            }
        }

        match connection.flush() {
            Ok(advanced) => {
                if advanced
                    && connection.claimed_pending_session
                    && matches!(connection.role, ConnectionRole::Attached { .. })
                    && let Some(pending) = &mut self.pending
                {
                    pending.deadline = Instant::now() + FIRST_ATTACH_TIMEOUT;
                }
            }
            Err(_) => disconnected = true,
        }
        if connection.eof {
            disconnected = true;
        }
        // The session becomes retained once the confirmation has been flushed.
        if !disconnected
            && connection.output.is_empty()
            && let ConnectionRole::ConfirmingAttach { client } = &connection.role
        {
            self.pending = None;
            connection.claimed_pending_session = false;
            connection.role = ConnectionRole::Attached {
                client: client.clone(),
            };
            self.session.select_client(
                connection
                    .role
                    .client()
                    .expect("the confirmed connection should retain its client identity"),
                None,
            );
            connection.send_clipboard_effects(&mut self.session)?;
        }

        Ok(disconnected
            || match connection.role {
                ConnectionRole::Unidentified { accepted }
                | ConnectionRole::AwaitHello { accepted } => {
                    accepted.elapsed() > Duration::from_secs(5)
                }
                ConnectionRole::Closing { deadline, .. }
                | ConnectionRole::RestartingClient { deadline, .. } => {
                    connection.output.is_empty() || Instant::now() >= deadline
                }
                ConnectionRole::Attached { .. }
                | ConnectionRole::ConfirmingAttach { .. }
                | ConnectionRole::Plugin(_) => false,
            })
    }

    fn handle_message(
        &mut self,
        connection: &mut Connection,
        earlier: &mut [Connection],
        later: &mut [Connection],
        message: ClientMessage,
        refresh_documents: &mut bool,
    ) -> Result<MessageOutcome> {
        if matches!(connection.role, ConnectionRole::AwaitHello { .. })
            && !matches!(
                message,
                ClientMessage::Hello { .. }
                    | ClientMessage::Status
                    | ClientMessage::ClaimPendingSession { .. }
                    | ClientMessage::StopForReplacement { .. }
                    | ClientMessage::PrepareRestart { .. }
            )
        {
            connection.reject("session requests require Hello with a matching protocol version")?;
            return Ok(MessageOutcome::EndBatch);
        }

        if self.pending.is_some() {
            let allowed = match &message {
                ClientMessage::Hello { .. }
                | ClientMessage::Status
                | ClientMessage::ClaimPendingSession { .. }
                | ClientMessage::Detach => true,
                ClientMessage::Attach { .. }
                | ClientMessage::Resync { .. }
                | ClientMessage::ConfirmAttach => connection.claimed_pending_session,
                _ => false,
            };
            if !allowed {
                connection.reject("session is awaiting its first terminal attachment")?;
                return Ok(MessageOutcome::EndBatch);
            }
        }

        match &connection.role {
            ConnectionRole::AwaitHello { .. } => {
                self.handle_initial_message(connection, earlier, later, &message)
            }
            ConnectionRole::Unidentified { .. } => self.handle_unidentified_message(
                connection,
                earlier,
                later,
                &message,
                refresh_documents,
            ),
            ConnectionRole::Attached { client } => {
                let client = client.clone();
                self.session.select_client(&client, None);
                match message {
                    ClientMessage::Restart {
                        target,
                        expected_session,
                        expected_instance,
                    } => self.restart(
                        connection,
                        &client,
                        has_attached_connection(earlier, later),
                        target,
                        &expected_session,
                        &expected_instance,
                    ),
                    ClientMessage::Command {
                        request_id,
                        server_instance: expected,
                        action,
                    } => {
                        *refresh_documents = true;
                        self.execute_command(
                            connection,
                            &client,
                            has_attached_connection(earlier, later),
                            request_id,
                            &expected,
                            action,
                        )
                    }
                    ClientMessage::Detach if self.pending.is_none() => {
                        self.detach(connection, &client, has_attached_connection(earlier, later))
                    }
                    message => self.handle_terminal_message(
                        connection,
                        &client,
                        message,
                        refresh_documents,
                    ),
                }
            }
            ConnectionRole::Plugin(_)
            | ConnectionRole::ConfirmingAttach { .. }
            | ConnectionRole::RestartingClient { .. }
            | ConnectionRole::Closing { .. } => Ok(MessageOutcome::Disconnect),
        }
    }

    fn detach(
        &mut self,
        connection: &mut Connection,
        client: &str,
        another_attached: bool,
    ) -> Result<MessageOutcome> {
        let offers_page_editor = !another_attached && self.terminals.has_page_editor(client);
        self.session
            .detach_workspace_drafts(client, offers_page_editor);
        connection.send(&ServerMessage::Detached {
            disposition: zess_protocol::ClientExitDisposition::Retained,
        })?;
        connection.close_after_flush();
        Ok(MessageOutcome::EndBatch)
    }

    fn restart(
        &mut self,
        connection: &mut Connection,
        client: &str,
        another_attached: bool,
        target: RestartTarget,
        expected_session: &SessionId,
        expected_instance: &ServerInstanceId,
    ) -> Result<MessageOutcome> {
        let plan = self.restart_plan(
            client,
            another_attached,
            target,
            expected_session,
            expected_instance,
        );
        let plan = match plan {
            Ok(plan) => plan,
            Err(reason) => {
                connection.send(&ServerMessage::RestartDenied {
                    reason: format!("{reason:#}"),
                })?;
                return Ok(MessageOutcome::Handled);
            }
        };
        connection.send(&ServerMessage::RestartReady { plan })?;
        match target {
            RestartTarget::Client => {
                connection.role = ConnectionRole::RestartingClient {
                    client: client.to_owned(),
                    deadline: Instant::now() + DRAIN_TIMEOUT,
                };
                // The new process keeps its terminal identity but starts both sequences at one.
                self.operations.reset_client(client);
                self.document_operations.reset_client(client);
            }
            RestartTarget::Session => {
                connection.close_after_flush();
                self.start_draining();
            }
        }
        Ok(MessageOutcome::EndBatch)
    }

    fn restart_plan(
        &self,
        client: &str,
        another_attached: bool,
        target: RestartTarget,
        expected_session: &SessionId,
        expected_instance: &ServerInstanceId,
    ) -> Result<RestartPlan> {
        ensure!(
            expected_session == &self.published.session_id
                && expected_instance == &self.published.server_instance,
            "Cannot restart because the session or server instance changed"
        );
        ensure!(
            target == RestartTarget::Client || !another_attached,
            "Detach the other terminals before restarting the session"
        );
        if target == RestartTarget::Client {
            self.check_restart_operations(Some(client), target)?;
            return Ok(RestartPlan::Client);
        }
        let session_id = self.prepare_restart(
            Some(client),
            false,
            self.session.config_path(),
            self.version.protocol_version,
            None,
        )?;
        Ok(RestartPlan::Session { session_id })
    }

    fn check_restart_operations(&self, client: Option<&str>, target: RestartTarget) -> Result<()> {
        ensure!(
            !self.operations.blocks_restart(client, target),
            "Wait for command results to be confirmed before restarting"
        );
        ensure!(
            !self.document_operations.blocks_restart(client, target),
            "Wait for Git staging to finish before restarting"
        );
        Ok(())
    }

    fn prepare_restart(
        &self,
        owner: Option<&str>,
        force: bool,
        config: Option<&Path>,
        protocol_version: u32,
        program: Option<&Path>,
    ) -> Result<SessionId> {
        let launch = self
            .restart_session
            .context("This server cannot launch its replacement")?;
        if !force {
            self.check_restart_operations(owner, RestartTarget::Session)?;
            ensure!(
                protocol_version == self.version.protocol_version || !self.session.modified(),
                "Save unsaved changes before restarting with a different protocol"
            );
            if let Some(draft) = self.terminals.draft_owners().next() {
                if Some(draft) == owner {
                    bail!("Finish or cancel the input draft before restarting the session");
                }
                bail!("Another terminal has an unsaved input draft in this session");
            }
        }
        let view = owner
            .and_then(|client| self.terminals.view(client))
            .or(self.session.restored_view.as_ref());
        let workspace = self.session.restart_workspace(view, force)?;
        let log_path = self.socket.log_path();
        let directory = log_path
            .parent()
            .context("missing session runtime directory")?;
        let handoff = tempfile::Builder::new()
            .prefix("zess-restart-")
            .tempfile_in(directory)
            .context("create restart workspace")?;
        let mut output = std::io::BufWriter::new(handoff.as_file());
        serde_json::to_writer(&mut output, &workspace).context("encode restart workspace")?;
        output.flush().context("write restart workspace")?;
        launch(RestartSpec {
            handoff: handoff.path(),
            workspace: self.session.workspace(),
            config,
            name: self.session.name(),
            endpoint: self.socket,
            protocol_version,
            program,
        })
    }

    fn management_restart(
        &mut self,
        attached: Option<&str>,
        force: bool,
        allow_attached: bool,
        config: Option<&Path>,
        protocol_version: u32,
        program: &Path,
    ) -> Result<SessionId> {
        ensure!(
            force || allow_attached || attached.is_none(),
            "session has attached terminals"
        );
        ensure!(
            force || attached.is_none() || !self.session.modified(),
            "Use :restart-session in the attached terminal or detach before restarting with unsaved changes"
        );
        ensure!(
            program.is_absolute(),
            "the replacement program path must be absolute"
        );
        let owner = attached.or_else(|| self.terminals.restart_owner());
        if let Some(client) = owner {
            self.session.select_client(client, None);
        }
        self.prepare_restart(
            owner,
            force,
            config.or_else(|| self.session.config_path()),
            protocol_version,
            Some(program),
        )
    }

    fn handle_initial_message(
        &mut self,
        connection: &mut Connection,
        earlier: &[Connection],
        later: &[Connection],
        message: &ClientMessage,
    ) -> Result<MessageOutcome> {
        match message {
            ClientMessage::Hello { version: peer } => {
                connection.send(&ServerMessage::Hello {
                    version: self.version.clone(),
                })?;
                if self.version.check_compatible(peer).is_err() {
                    connection.close_after_flush();
                    return Ok(MessageOutcome::EndBatch);
                }
                connection.role = ConnectionRole::Unidentified {
                    accepted: Instant::now(),
                };
            }
            ClientMessage::Status => {
                connection.send(&self.status(has_attached_connection(earlier, later)))?;
                connection.close_after_flush();
                return Ok(MessageOutcome::EndBatch);
            }
            ClientMessage::ClaimPendingSession { pid } => {
                let Some(pending) = &mut self.pending else {
                    connection.reject("session is unavailable for first attachment")?;
                    return Ok(MessageOutcome::EndBatch);
                };
                if pending.claimed || *pid != self.process_id {
                    connection.reject("session is unavailable for first attachment")?;
                    return Ok(MessageOutcome::EndBatch);
                }
                pending.claimed = true;
                connection.claimed_pending_session = true;
                connection.send(&self.status(has_attached_connection(earlier, later)))?;
            }
            ClientMessage::PrepareRestart {
                protocol_version,
                program,
                expected_session,
                expected_instance,
                force,
                allow_attached,
                config,
            } => {
                if expected_session != &self.published.session_id
                    || expected_instance != &self.published.server_instance
                {
                    connection.reject("session identity changed before restart")?;
                    return Ok(MessageOutcome::EndBatch);
                }
                let attached = earlier
                    .iter()
                    .chain(later)
                    .rev()
                    .find(|connection| connection.role.attached())
                    .and_then(|connection| connection.role.client())
                    .map(String::as_str);
                match self.management_restart(
                    attached,
                    *force,
                    *allow_attached,
                    config.as_deref(),
                    *protocol_version,
                    program,
                ) {
                    Ok(session_id) => {
                        self.start_draining();
                        connection.send(&ServerMessage::RestartPrepared { session_id })?;
                    }
                    Err(error) => connection.reject(&format!("{error:#}"))?,
                }
                return Ok(MessageOutcome::EndBatch);
            }
            ClientMessage::StopForReplacement {
                expected_session,
                expected_instance,
                force,
            } => {
                let attached = has_attached_connection(earlier, later);
                if expected_session != &self.published.session_id
                    || expected_instance != &self.published.server_instance
                {
                    connection.reject("session identity changed before replacement")?;
                } else if !*force && (attached || self.session.modified()) {
                    connection.reject("session has attached terminals or unsaved changes")?;
                } else {
                    self.start_draining();
                    connection.send(&ServerMessage::Exited)?;
                }
                return Ok(MessageOutcome::EndBatch);
            }
            _ => return Ok(MessageOutcome::Disconnect),
        }
        Ok(MessageOutcome::Handled)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "The initial message handler keeps attach checks, terminal identity, and snapshot publication together before accepting that connection as an attached terminal."
    )]
    fn handle_unidentified_message(
        &mut self,
        connection: &mut Connection,
        earlier: &mut [Connection],
        later: &mut [Connection],
        message: &ClientMessage,
        refresh_documents: &mut bool,
    ) -> Result<MessageOutcome> {
        match message {
            ClientMessage::Status => {
                connection.send(&self.status(has_attached_connection(earlier, later)))?;
                connection.close_after_flush();
                return Ok(MessageOutcome::EndBatch);
            }
            ClientMessage::PluginCall {
                expected_instance,
                session_id,
            } => {
                if expected_instance != &self.published.server_instance
                    || session_id != &self.published.session_id
                {
                    connection.reject("session identity changed before the plugin call")?;
                } else {
                    let Ok(call) = plugin::Call::start(connection) else {
                        return Ok(MessageOutcome::Disconnect);
                    };
                    connection.role = ConnectionRole::Plugin(call);
                }
                return Ok(MessageOutcome::EndBatch);
            }
            ClientMessage::ClaimPendingSession { .. } => {
                connection.reject("session is unavailable for first attachment")?;
                return Ok(MessageOutcome::EndBatch);
            }
            ClientMessage::Stop { force } => {
                if !*force && self.session.modified() {
                    connection.reject(
                        "unsaved buffers; save them first or use --force to discard them",
                    )?;
                } else {
                    self.start_draining();
                }
                return Ok(MessageOutcome::EndBatch);
            }
            ClientMessage::Attach {
                expected_session,
                client_id,
                width,
                height,
                files,
                initial_documents,
            } => {
                let another_attached = has_attached_connection(earlier, later);
                let attachment = earlier
                    .iter_mut()
                    .chain(later.iter_mut())
                    .find(|other| other.role.client() == Some(client_id));
                if expected_session
                    .as_ref()
                    .is_some_and(|expected| expected != &self.published.session_id)
                {
                    connection.reject(
                        "session identity changed; the original session is no longer available",
                    )?;
                    return Ok(MessageOutcome::Handled);
                }
                if attachment.is_some() && (self.pending.is_some() || expected_session.is_none()) {
                    connection.reject(
                        "the terminal is already attached; reconnect with its session identity",
                    )?;
                    return Ok(MessageOutcome::Handled);
                }
                if client_id.is_empty() || client_id.len() > 128 {
                    return Ok(MessageOutcome::Disconnect);
                }

                let server_instance = &self.published.server_instance;
                let Some(terminal) = self.terminals.attach(
                    &mut self.session,
                    client_id,
                    server_instance,
                    another_attached,
                    *initial_documents,
                ) else {
                    connection.reject("restoring this draft requires an interactive terminal")?;
                    return Ok(MessageOutcome::EndBatch);
                };
                self.session.select_client(client_id, None);
                if !self
                    .session
                    .attach_review_drafts(*initial_documents, terminal.workspace_view.as_ref())
                {
                    connection.reject(
                        "this terminal has a review draft and must restore its documents",
                    )?;
                    return Ok(MessageOutcome::EndBatch);
                }
                if let Some(attached) = attachment {
                    attached.detach_resources(
                        &mut self.session,
                        terminal.workspace_view.as_ref(),
                        |id| self.operations.retains_page_document(id),
                    );
                    attached.supersede()?;
                }
                connection.role = ConnectionRole::Attached {
                    client: client_id.clone(),
                };
                self.session.resize(*width, *height);
                if !files.is_empty() && !terminal.opened_paths {
                    terminal.opened_paths = true;
                    self.session.open_paths(files);
                    *refresh_documents = true;
                }
                if self.pending.is_some() {
                    connection.send(&ServerMessage::AttachPending)?;
                }
                let published = &mut terminal.published;
                published.refresh(&mut self.session);
                let documents = if *initial_documents {
                    self.document_operations.subscribe_initial_documents(
                        &mut self.session,
                        connection,
                        &published.semantic,
                        terminal.workspace_view.as_ref(),
                    )
                } else {
                    Vec::new()
                };
                if let Some(view) = &mut terminal.workspace_view {
                    self.session.refresh_modified_page_models(view);
                }
                connection.send(&ServerMessage::Attached {
                    server_instance: server_instance.clone(),
                    context_epoch: terminal.context_epoch,
                    workspace_view: self
                        .session
                        .restored_workspace_view(terminal.workspace_view.as_ref()),
                    documents,
                })?;
                connection.send(&published.snapshot(&self.session))?;
                self.operations
                    .resend(client_id, server_instance, connection)?;
                if self.pending.is_none() {
                    connection.send_clipboard_effects(&mut self.session)?;
                }
            }
            _ => return Ok(MessageOutcome::Disconnect),
        }
        Ok(MessageOutcome::Handled)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "The attached message dispatch shares one terminal and server instance across command completion, resynchronization, and document updates."
    )]
    fn handle_terminal_message(
        &mut self,
        connection: &mut Connection,
        client: &str,
        message: ClientMessage,
        refresh_documents: &mut bool,
    ) -> Result<MessageOutcome> {
        let terminal = self
            .terminals
            .get_mut(client)
            .expect("an attached client should have terminal state");
        let server_instance = &self.published.server_instance;
        match message {
            ClientMessage::ConfirmAttach
                if connection.claimed_pending_session
                    && !connection.eof
                    && self
                        .pending
                        .as_ref()
                        .is_some_and(|pending| Instant::now() < pending.deadline) =>
            {
                connection.send(&ServerMessage::AttachConfirmed)?;
                connection.role = ConnectionRole::ConfirmingAttach {
                    client: client.to_owned(),
                };
                return Ok(MessageOutcome::EndBatch);
            }
            ClientMessage::Document(request) => {
                self.document_operations
                    .request(&mut self.session, connection, request)?;
                terminal.published.publish(&mut self.session, connection)?;
                *refresh_documents = true;
            }
            ClientMessage::CodeActions { request } => {
                self.session.request_code_actions(&request);
            }
            ClientMessage::CancelCodeActions { id } => {
                self.session.cancel_code_actions(id);
            }
            ClientMessage::DismissCodeActions { menu } => {
                self.session.dismiss_code_actions(menu);
            }
            ClientMessage::CopySymbolName { id, position } => {
                self.session.request_symbol_name(id, position);
            }
            ClientMessage::InlayHints { view_id, request } => {
                self.session.request_inlay_hints(view_id, request);
            }
            ClientMessage::FormatStatusline { id, name, context } => {
                let result = self
                    .session
                    .format_client_statusline(&name, &context)
                    .map_err(|error| zess_error::ErrorReport::capture(&error));
                connection.send(&ServerMessage::FormattedStatusline { id, result })?;
            }
            ClientMessage::SaveWorkspaceView { mut view } => {
                match self.session.save_workspace_drafts(client, &mut view) {
                    Ok(changed) => *refresh_documents |= changed,
                    Err(error) => {
                        connection.reject(&error.to_string())?;
                        return Ok(MessageOutcome::EndBatch);
                    }
                }
                terminal.workspace_view = Some(view);
                connection.send(&ServerMessage::WorkspaceViewSaved)?;
            }
            ClientMessage::Resize { width, height } => {
                self.session.resize(width, height);
                terminal.published.publish(&mut self.session, connection)?;
            }
            ClientMessage::TerminalFocus {
                generation,
                focused,
            } => {
                if connection
                    .terminal_focus
                    .generation()
                    .is_some_and(|current| generation <= current)
                {
                    return Ok(MessageOutcome::Ignored);
                }
                connection.terminal_focus = if focused {
                    TerminalFocus::Focused {
                        generation,
                        refresh: generation != 0,
                    }
                } else {
                    TerminalFocus::Unfocused { generation }
                };
            }
            ClientMessage::ClipboardResponse { id, text, error } => {
                self.session.complete_clipboard_read(id, text, error);
                connection.send_clipboard_effects(&mut self.session)?;
                terminal.published.publish(&mut self.session, connection)?;
                *refresh_documents = true;
            }
            ClientMessage::Resync { session_id, .. } => {
                if session_id == self.published.session_id {
                    terminal.published.refresh(&mut self.session);
                    connection.send(&terminal.published.snapshot(&self.session))?;
                    self.operations
                        .resend(client, server_instance, connection)?;
                } else {
                    connection.send(&ServerMessage::Rejected {
                        reason: "session identity changed".into(),
                    })?;
                    if self.pending.is_some() {
                        connection.close_after_flush();
                        return Ok(MessageOutcome::EndBatch);
                    }
                }
            }
            ClientMessage::Resource { request } => {
                self.session.handle_resource(request);
            }
            ClientMessage::QueryOperation {
                request_id,
                server_instance: expected,
            } => {
                let result = if &expected == server_instance {
                    self.operations.result(client, request_id)
                } else {
                    OperationResult::Unknown
                };
                connection.send(&ServerMessage::CommandResult {
                    request_id,
                    server_instance: server_instance.clone(),
                    result,
                })?;
            }
            ClientMessage::ResultAck {
                request_id,
                server_instance: expected,
            } => {
                if &expected == server_instance
                    && let Some(id) = self.operations.acknowledge(client, request_id)
                    && !connection.owns_page_document(id, terminal.workspace_view.as_ref())
                    && !self.operations.retains_page_document(id)
                {
                    let _ = self.session.close_page_document(id, false);
                    terminal.published.publish(&mut self.session, connection)?;
                }
            }
            _ => return Ok(MessageOutcome::Disconnect),
        }
        Ok(MessageOutcome::Handled)
    }

    fn execute_command(
        &mut self,
        connection: &mut Connection,
        client: &str,
        another_attached: bool,
        request_id: RequestId,
        expected: &ServerInstanceId,
        action: CommandAction,
    ) -> Result<MessageOutcome> {
        let client_exit = matches!(
            &action,
            CommandAction::ClientExit { .. } | CommandAction::ForceClientExit { .. }
        );
        let another_draft = client_exit && self.session.other_drafts(client);
        let terminal = self
            .terminals
            .get_mut(client)
            .expect("an attached client should have terminal state");
        let server_instance = &self.published.server_instance;
        let page_command = matches!(
            &action,
            CommandAction::PagePrompt { .. }
                | CommandAction::Invoke {
                    target: CommandTarget::Page { .. },
                    ..
                }
                | CommandAction::Request {
                    target: CommandTarget::Page { .. },
                    ..
                }
        );
        let exit_policy = if another_attached || another_draft {
            zess_plugin::OnClientExit::Keep
        } else {
            self.session.on_client_exit()
        };
        let result = if expected == server_instance {
            let (result, delta) = self.operations.execute(
                client,
                request_id,
                action,
                &mut self.session,
                terminal,
                exit_policy,
            );
            if let Some(delta) = delta {
                connection.send(&delta)?;
            }
            result
        } else {
            OperationResult::Unknown
        };
        if result == OperationResult::Pending {
            connection.last_clipboard_read = None;
        }
        connection.send_clipboard_effects(&mut self.session)?;
        terminal.published.publish(&mut self.session, connection)?;
        // The client releases its pending edit when the result arrives.
        // Publish the model's modified flag first, even when no navigation occurred.
        if page_command
            || matches!(
                &result,
                OperationResult::Completed {
                    outcome: CommandOutcome::PageApplied { .. },
                    ..
                }
            )
        {
            publish_resources(&mut self.session, Some(connection))?;
        }
        if matches!(
            &result,
            OperationResult::Completed {
                outcome: CommandOutcome::ProjectHistoryChanged { .. },
                ..
            }
        ) {
            connection.publish_documents(&mut self.session)?;
        }
        let exited = client_exit
            && matches!(
                &result,
                OperationResult::Completed {
                    outcome: CommandOutcome::Applied,
                    ..
                }
            );
        connection.send(&ServerMessage::CommandResult {
            request_id,
            server_instance: server_instance.clone(),
            result,
        })?;
        if !exited {
            return Ok(MessageOutcome::Handled);
        }

        let disposition =
            if exit_policy == zess_plugin::OnClientExit::StopIfUnused && !self.session.modified() {
                zess_protocol::ClientExitDisposition::Stopping
            } else {
                zess_protocol::ClientExitDisposition::Retained
            };
        connection.send(&ServerMessage::Detached { disposition })?;
        connection.close_after_flush();
        if disposition == zess_protocol::ClientExitDisposition::Stopping {
            self.start_draining();
        }
        Ok(MessageOutcome::EndBatch)
    }
}

/// Serves a session and optionally reports its initial status after initialization.
pub fn serve_with_platform_on_ready(
    ipc: &dyn LocalIpc,
    socket: &SocketPath,
    session: Session,
    platform: &dyn Platform,
    lifetime: SessionLifetime,
    on_ready: Option<&mut dyn FnMut(ServerMessage) -> Result<()>>,
) -> Result<()> {
    serve_with_restart(
        ipc,
        socket,
        session,
        platform,
        lifetime,
        ServerCallbacks {
            on_ready,
            ..ServerCallbacks::default()
        },
    )
}

pub fn serve_with_restart(
    ipc: &dyn LocalIpc,
    socket: &SocketPath,
    session: Session,
    platform: &dyn Platform,
    lifetime: SessionLifetime,
    callbacks: ServerCallbacks<'_>,
) -> Result<()> {
    let mut server = SessionServer::new(session, socket, callbacks.restart, platform, lifetime)?;
    if let Some(on_prepared) = callbacks.on_prepared {
        on_prepared(server.status(false))?;
    }
    let listener = ipc.bind(socket)?;
    listener.set_nonblocking(true)?;
    if let Some(on_ready) = callbacks.on_ready {
        on_ready(server.status(false))?;
    }
    server.run(&listener)
}

/// Serves with caller-supplied IPC, host identity facts, and initial session lifetime.
pub fn serve_with_platform(
    ipc: &dyn LocalIpc,
    socket: &SocketPath,
    session: Session,
    platform: &dyn Platform,
    lifetime: SessionLifetime,
) -> Result<()> {
    serve_with_platform_on_ready(ipc, socket, session, platform, lifetime, None)
}

/// Serve independently attached terminals and retain their session on detach.
pub fn serve(ipc: &dyn LocalIpc, socket: &SocketPath, session: Session) -> Result<()> {
    serve_with_platform(
        ipc,
        socket,
        session,
        &NativePlatform,
        SessionLifetime::Retained,
    )
}
