use std::{ops::ControlFlow, sync::Arc, time::Instant};

use anyhow::{Context, Result};
use zess_error::ErrorReport;
use zess_ipc::WakeSignal;
use zess_plugin::BindingCatalog;
use zess_protocol::{
    ClientMessage, ConnectionError, Retriable, ServerInstanceId, ServerMessage, SessionId,
};

use super::{
    ATTACH_TIMEOUT, ClientUiState, Connection, ConnectionFactory, ConnectionPage,
    ConnectionProgress, ConnectionStream, ConnectionTask, EXIT_NOTICE_TIMEOUT,
    MAX_CONNECT_ATTEMPTS, RECONNECT_INTERVAL, RemoteStateCache, Restart, ResumeClient,
    client_detach::ClientDetach,
};

#[derive(Clone, Copy)]
enum AttachKind {
    Retained,
    Pending,
}

pub(super) struct AttachMetadata {
    pub(super) workspace_view: Option<zess_protocol::workspace_view::WorkspaceView>,
    pub(super) epoch: u64,
    pub(super) documents: Vec<zess_protocol::document::DocumentSnapshot>,
}

struct AwaitingSnapshot {
    kind: AttachKind,
    server: ServerInstanceId,
    metadata: AttachMetadata,
}

enum Attachment {
    AwaitingResponse(AttachKind),
    AwaitingSnapshot(AwaitingSnapshot),
    Confirming {
        metadata: AttachMetadata,
        snapshot: Box<RemoteStateCache>,
    },
}

type ConnectionResult = (
    Box<dyn ConnectionFactory>,
    Result<Box<dyn ConnectionStream>, ConnectionError>,
);

struct Attaching {
    attachment: Attachment,
    deadline: Instant,
    attempts: u8,
}

pub(super) struct LiveConnection {
    transport: Connection,
    attaching: Option<Attaching>,
    resync_deadline: Option<Instant>,
    exit_deadline: Option<Instant>,
}

impl LiveConnection {
    const fn synchronized(&self) -> bool {
        self.attaching.is_none() && self.resync_deadline.is_none()
    }

    fn accept_confirmation(&mut self) -> Result<StateUpdate> {
        let Some(Attaching {
            attachment: Attachment::Confirming { metadata, snapshot },
            ..
        }) = self.attaching.take()
        else {
            anyhow::bail!("unexpected zess attachment confirmation");
        };
        self.resync_deadline = None;
        Ok(StateUpdate::Snapshot {
            snapshot: ClientSnapshot {
                snapshot: *snapshot,
                source: SnapshotSource::Attachment(metadata),
            },
            catalog: None,
        })
    }

    fn read_idle(&self, now: Instant) -> bool {
        self.transport
            .last_read
            .is_none_or(|last_read| now >= last_read + ATTACH_TIMEOUT)
    }

    fn request_resync(&mut self, session_id: SessionId, state_revision: u64) -> Result<()> {
        self.transport.send(&ClientMessage::Resync {
            session_id,
            state_revision,
        })?;
        self.resync_deadline = Some(Instant::now() + ATTACH_TIMEOUT);
        Ok(())
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "The attachment snapshot carries its metadata inline until the client loop consumes it to finish attaching or reconnecting."
)]
pub(super) enum SnapshotSource {
    Refresh,
    Resync,
    Attachment(AttachMetadata),
}

pub(super) struct ClientSnapshot {
    pub(super) snapshot: RemoteStateCache,
    pub(super) source: SnapshotSource,
}

#[expect(
    clippy::large_enum_variant,
    reason = "The client loop consumes each update immediately and can move a new state cache out of the snapshot or delta."
)]
pub(super) enum StateUpdate {
    Unchanged,
    AwaitingConfirmation(BindingCatalog),
    Snapshot {
        snapshot: ClientSnapshot,
        catalog: Option<BindingCatalog>,
    },
    Delta(RemoteStateCache),
    Disconnected,
}

pub(super) struct AttachRequest<'a> {
    pub(super) client_id: &'a str,
    pub(super) files: &'a [String],
    pub(super) session: Option<&'a SessionId>,
    pub(super) size: (u16, u16),
}

#[expect(
    clippy::large_enum_variant,
    reason = "The client loop holds one connection state and keeps the live transport inline across reads and writes."
)]
pub(super) enum ClientConnection {
    Disconnected {
        factory: Box<dyn ConnectionFactory>,
        retry_at: Instant,
        attempts: u8,
    },
    Connecting {
        task: ConnectionTask<ConnectionResult>,
        attempts: u8,
    },
    Cancelling {
        task: ConnectionTask<ConnectionResult>,
        failure: Option<anyhow::Error>,
    },
    Live {
        factory: Box<dyn ConnectionFactory>,
        link: LiveConnection,
    },
    Failed {
        factory: Box<dyn ConnectionFactory>,
        error: anyhow::Error,
    },
}

impl ClientConnection {
    pub(super) fn disconnected(factory: Box<dyn ConnectionFactory>) -> Self {
        Self::Disconnected {
            factory,
            retry_at: Instant::now(),
            attempts: 0,
        }
    }

    fn retry_or_fail(
        factory: Box<dyn ConnectionFactory>,
        attempts: u8,
        error: ConnectionError,
    ) -> Self {
        if attempts >= MAX_CONNECT_ATTEMPTS || !error.is_retriable() {
            Self::Failed {
                factory,
                error: error.into_cause(),
            }
        } else {
            Self::Disconnected {
                factory,
                retry_at: Instant::now() + RECONNECT_INTERVAL,
                attempts,
            }
        }
    }

    pub(super) fn disconnected_after(self, error: ConnectionError) -> Self {
        let Self::Live { factory, link } = self else {
            return self;
        };
        let attempts = link.attaching.map_or(0, |attaching| attaching.attempts);
        Self::retry_or_fail(factory, attempts, error)
    }

    pub(super) fn fail(self, error: anyhow::Error) -> Self {
        self.disconnected_after(ConnectionError::non_retryable(error))
    }

    pub(super) fn advance(
        self,
        page: &mut ConnectionPage,
        ui: &mut ClientUiState,
        wake: &Arc<WakeSignal>,
        request: &AttachRequest<'_>,
    ) -> Result<Option<Self>> {
        let AttachRequest {
            client_id,
            files,
            session,
            size: (width, height),
        } = *request;
        let next = match self {
            Self::Cancelling { mut task, failure } => {
                let Some(finished) = task.finish() else {
                    return Ok(Some(Self::Cancelling { task, failure }));
                };
                let (factory, _) = finished?;
                page.reset();
                ui.dirty = true;
                return Ok(failure.map(|error| Self::Failed { factory, error }));
            }
            Self::Connecting { mut task, attempts } => {
                task.update(page);
                let Some(finished) = task.finish() else {
                    return Ok(Some(Self::Connecting { task, attempts }));
                };
                task.update(page);
                let (factory, result) = finished?;
                let attempt = result.and_then(|stream| {
                    Connection::connect(
                        stream,
                        wake.clone(),
                        client_id,
                        files,
                        session,
                        width,
                        height,
                    )
                });
                ui.dirty = true;
                match attempt {
                    Ok(transport) => {
                        page.progress = ConnectionProgress {
                            message: "Connected; attaching…".into(),
                            bytes: None,
                        };
                        ui.notice = None;
                        Self::Live {
                            factory,
                            link: LiveConnection {
                                transport,
                                attaching: Some(Attaching {
                                    attachment: Attachment::AwaitingResponse(AttachKind::Retained),
                                    deadline: Instant::now() + ATTACH_TIMEOUT,
                                    attempts,
                                }),
                                resync_deadline: None,
                                exit_deadline: None,
                            },
                        }
                    }
                    Err(error) => {
                        ui.show_error(zess_error::ErrorReport::from_error(&error));
                        Self::retry_or_fail(factory, attempts, error)
                    }
                }
            }
            Self::Disconnected {
                mut factory,
                retry_at,
                attempts,
            } if Instant::now() >= retry_at => {
                page.reset();
                let task = ConnectionTask::start(session.cloned(), wake.clone(), move |context| {
                    let result = factory.connect(context);
                    let result = match context.cancellation().check() {
                        Ok(()) => result,
                        Err(error) => Err(ConnectionError::non_retryable(error)),
                    };
                    (factory, result)
                })?;
                ui.dirty = true;
                Self::Connecting {
                    task,
                    attempts: attempts + 1,
                }
            }
            current => current,
        };
        Ok(Some(next))
    }

    pub(super) fn factory(&self) -> Option<&dyn ConnectionFactory> {
        match self {
            Self::Disconnected { factory, .. }
            | Self::Live { factory, .. }
            | Self::Failed { factory, .. } => Some(factory.as_ref()),
            Self::Connecting { .. } | Self::Cancelling { .. } => None,
        }
    }

    const fn link_mut(&mut self) -> Option<&mut LiveConnection> {
        match self {
            Self::Live { link, .. } => Some(link),
            _ => None,
        }
    }

    fn active_mut(&mut self) -> Option<&mut Connection> {
        self.link_mut().map(|link| &mut link.transport)
    }

    pub(super) fn wait_for_server_exit(&mut self) -> Result<()> {
        self.active_mut()
            .context("server exit has no connection")?
            .wait_for_server_exit()
    }

    pub(super) fn await_exit_notice(&mut self) {
        let link = self
            .link_mut()
            .expect("an accepted exit request should belong to the attached connection");
        link.exit_deadline = Some(Instant::now() + EXIT_NOTICE_TIMEOUT);
    }

    pub(super) const fn waiting_for_exit(&self) -> bool {
        matches!(self, Self::Live { link, .. } if link.exit_deadline.is_some())
    }

    pub(super) const fn draining(&self) -> bool {
        matches!(self, Self::Live { link, .. } if link.exit_deadline.is_some() || !link.transport.writable())
    }

    pub(super) fn poll(mut self, ui: &mut ClientUiState) -> Result<(Self, Vec<ServerMessage>)> {
        match self.active_mut().map(Connection::poll).transpose() {
            Ok(messages) => Ok((self, messages.unwrap_or_default())),
            Err(error) if self.waiting_for_exit() => Err(error
                .into_cause()
                .context("exit was accepted but the server did not confirm it")),
            Err(error) => {
                let source = ErrorReport::from_error(&error);
                let connection = self.disconnected_after(error);
                if matches!(connection, Self::Disconnected { .. }) {
                    ui.show_error(ErrorReport {
                        message: "Disconnected; reconnecting".into(),
                        source: Some(Box::new(source)),
                    });
                }
                ui.dirty = true;
                Ok((connection, Vec::new()))
            }
        }
    }

    pub(super) const fn attached(&self) -> bool {
        matches!(self, Self::Live { link, .. } if link.attaching.is_none())
    }

    pub(super) fn attached_mut(&mut self) -> Option<&mut Connection> {
        self.link_mut()
            .filter(|link| link.attaching.is_none())
            .map(|link| &mut link.transport)
    }

    fn attachment_mut(&mut self) -> Option<&mut Attachment> {
        Some(&mut self.link_mut()?.attaching.as_mut()?.attachment)
    }

    pub(super) const fn synchronized(&self) -> bool {
        matches!(self, Self::Live { link, .. } if link.synchronized())
    }

    pub(super) fn synchronized_mut(&mut self) -> Option<&mut Connection> {
        self.link_mut()
            .filter(|link| link.synchronized())
            .map(|link| &mut link.transport)
    }

    pub(super) fn accept_state(
        mut self,
        message: ServerMessage,
        previous: Option<&RemoteStateCache>,
        ui: &mut ClientUiState,
    ) -> Result<(Self, StateUpdate)> {
        let update = match message {
            ServerMessage::AttachPending => {
                let Some(Attachment::AwaitingResponse(kind @ AttachKind::Retained)) =
                    self.attachment_mut()
                else {
                    anyhow::bail!("unexpected pending zess attachment");
                };
                *kind = AttachKind::Pending;
                StateUpdate::Unchanged
            }
            ServerMessage::Attached {
                server_instance,
                context_epoch,
                workspace_view,
                documents,
            } => {
                ui.dirty = true;
                if previous.is_some_and(|state| state.server_instance != server_instance) {
                    return Ok((
                        self.fail(anyhow::anyhow!(
                            "the original zess server is no longer available"
                        )),
                        StateUpdate::Disconnected,
                    ));
                }
                let attachment = self
                    .attachment_mut()
                    .context("unexpected zess attachment")?;
                let Attachment::AwaitingResponse(kind) = *attachment else {
                    anyhow::bail!("unexpected duplicate zess attachment");
                };
                *attachment = Attachment::AwaitingSnapshot(AwaitingSnapshot {
                    kind,
                    server: server_instance,
                    metadata: AttachMetadata {
                        epoch: context_epoch,
                        workspace_view,
                        documents,
                    },
                });
                StateUpdate::Unchanged
            }
            ServerMessage::Snapshot {
                session_id,
                server_instance,
                state_revision,
                bindings,
                state,
            } => {
                return self.accept_snapshot(
                    RemoteStateCache {
                        session_id,
                        server_instance,
                        revision: state_revision,
                        state,
                    },
                    bindings,
                    previous,
                    ui,
                );
            }
            ServerMessage::AttachConfirmed => {
                let link = self
                    .link_mut()
                    .context("attachment confirmation has no connection")?;
                link.accept_confirmation()?
            }
            ServerMessage::Delta {
                session_id,
                server_instance,
                base_revision,
                state_revision,
                delta,
            } => {
                let link = self.link_mut().context("delta has no connection")?;
                if link.resync_deadline.is_some() {
                    return Ok((self, StateUpdate::Unchanged));
                }
                if let Some(mut next) = previous.cloned()
                    && next.apply_delta(
                        &session_id,
                        &server_instance,
                        base_revision,
                        state_revision,
                        delta,
                    )
                    && next.state.validate().is_ok()
                {
                    StateUpdate::Delta(next)
                } else {
                    link.request_resync(session_id, previous.map_or(0, |state| state.revision))?;
                    ui.show_notice("Synchronizing session state...");
                    StateUpdate::Unchanged
                }
            }
            _ => unreachable!("only session state messages change connection synchronization"),
        };
        Ok((self, update))
    }

    fn accept_snapshot(
        self,
        snapshot: RemoteStateCache,
        bindings: BindingCatalog,
        previous: Option<&RemoteStateCache>,
        ui: &mut ClientUiState,
    ) -> Result<(Self, StateUpdate)> {
        let Self::Live { factory, mut link } = self else {
            anyhow::bail!("snapshot has no connection");
        };
        let expected_session = previous
            .map(|state| &state.session_id)
            .or(link.transport.expected_session.as_ref());
        let awaiting = match link.attaching.take() {
            Some(Attaching {
                attachment: Attachment::AwaitingSnapshot(snapshot),
                deadline,
                attempts,
            }) => Some((snapshot, deadline, attempts)),
            Some(_) => anyhow::bail!("unexpected zess snapshot during attachment"),
            None => None,
        };
        let expected_server = awaiting
            .as_ref()
            .map(|(snapshot, ..)| &snapshot.server)
            .or_else(|| previous.map(|state| &state.server_instance));
        let error = if expected_session.is_some_and(|expected| expected != &snapshot.session_id) {
            Some("the original zess session is no longer available")
        } else if expected_server.is_some_and(|expected| expected != &snapshot.server_instance) {
            Some("the original zess server is no longer available")
        } else {
            None
        };
        if let Some(error) = error {
            ui.dirty = true;
            let connection = Self::Live { factory, link }.fail(anyhow::anyhow!(error));
            return Ok((connection, StateUpdate::Disconnected));
        }
        if let Err(error) = snapshot.state.validate() {
            ui.dirty = true;
            if let Some((initial, deadline, attempts)) = awaiting {
                if matches!(initial.kind, AttachKind::Pending) {
                    ui.show_notice(format!(
                        "Could not synchronize pending session; reconnecting: {error}"
                    ));
                    let cause = ConnectionError::retryable(anyhow::anyhow!(
                        "Could not synchronize pending session: {error}"
                    ));
                    return Ok((
                        Self::retry_or_fail(factory, attempts, cause),
                        StateUpdate::Disconnected,
                    ));
                }
                link.attaching = Some(Attaching {
                    attachment: Attachment::AwaitingSnapshot(initial),
                    deadline,
                    attempts,
                });
            }
            link.request_resync(
                snapshot.session_id,
                previous.map_or(0, |state| state.revision),
            )?;
            ui.show_notice(format!("Synchronizing session state: {error}"));
            return Ok((Self::Live { factory, link }, StateUpdate::Unchanged));
        }
        let source = match awaiting {
            Some((
                AwaitingSnapshot {
                    kind: AttachKind::Pending,
                    metadata,
                    ..
                },
                deadline,
                attempts,
            )) => {
                link.attaching = Some(Attaching {
                    attachment: Attachment::Confirming {
                        metadata,
                        snapshot: Box::new(snapshot),
                    },
                    deadline,
                    attempts,
                });
                link.transport.send(&ClientMessage::ConfirmAttach)?;
                return Ok((
                    Self::Live { factory, link },
                    StateUpdate::AwaitingConfirmation(bindings),
                ));
            }
            Some((AwaitingSnapshot { metadata, .. }, ..)) => {
                link.resync_deadline = None;
                SnapshotSource::Attachment(metadata)
            }
            None if link.resync_deadline.take().is_some() => SnapshotSource::Resync,
            None => SnapshotSource::Refresh,
        };
        Ok((
            Self::Live { factory, link },
            StateUpdate::Snapshot {
                snapshot: ClientSnapshot { snapshot, source },
                catalog: Some(bindings),
            },
        ))
    }

    pub(super) fn expire(
        self,
        now: Instant,
        ui: &mut ClientUiState,
        page: &mut ConnectionPage,
        detach: &mut ClientDetach,
    ) -> Result<Self> {
        if let Err(error) = detach.check_restart_timeout(now) {
            detach.abandon_unconfirmed_restart();
            ui.dirty = true;
            return Ok(self
                .stop(page, Some(error))
                .expect("a failed restart retains the connection factory for retry"));
        }
        let Self::Live { link, .. } = &self else {
            return Ok(self);
        };
        if let Some(deadline) = link.exit_deadline {
            anyhow::ensure!(
                now < deadline,
                "timed out waiting for the server to confirm exit"
            );
            return Ok(self);
        }
        if !link.read_idle(now) {
            return Ok(self);
        }
        let (message, notice) = if link
            .attaching
            .as_ref()
            .is_some_and(|attaching| now >= attaching.deadline)
        {
            (
                "Timed out waiting for server attachment",
                "Timed out waiting for server attachment",
            )
        } else if link.resync_deadline.is_some_and(|deadline| now >= deadline) {
            (
                "Timed out synchronizing session state",
                "Timed out synchronizing session state; reconnecting",
            )
        } else {
            return Ok(self);
        };
        ui.show_notice(notice);
        Ok(self.disconnected_after(ConnectionError::retryable(anyhow::anyhow!(message))))
    }

    pub(super) fn cancel(
        self,
        page: &mut ConnectionPage,
        resuming: bool,
        detach: &mut ClientDetach,
    ) -> Result<Option<Self>> {
        detach.abandon_unconfirmed_restart();
        let resuming = resuming || detach.recovering();
        if let Self::Failed { error, .. } = self {
            return if resuming { Ok(None) } else { Err(error) };
        }
        let failure = resuming.then(|| anyhow::anyhow!("Session recovery cancelled"));
        Ok(self.stop(page, failure))
    }

    fn stop(self, page: &mut ConnectionPage, failure: Option<anyhow::Error>) -> Option<Self> {
        match self {
            Self::Connecting { task, .. } => {
                page.cancel();
                task.cancel();
                Some(Self::Cancelling { task, failure })
            }
            Self::Cancelling { .. } => Some(self),
            Self::Live { factory, .. }
            | Self::Disconnected { factory, .. }
            | Self::Failed { factory, .. } => failure.map(|error| Self::Failed { factory, error }),
        }
    }

    pub(super) fn retry(
        self,
        page: &mut ConnectionPage,
        resume: Option<&SessionId>,
        client_id: &str,
    ) -> ControlFlow<Restart, Self> {
        let Self::Failed { factory, .. } = self else {
            return ControlFlow::Continue(self);
        };
        if let Some(session) = resume {
            return match factory.prepare_restart(session, client_id) {
                Ok(launch) => ControlFlow::Break(Restart::Client {
                    launch,
                    factory,
                    resume: ResumeClient {
                        session: session.clone(),
                        client_id: client_id.to_owned(),
                    },
                }),
                Err(error) => ControlFlow::Continue(Self::Failed { factory, error }),
            };
        }
        page.reset();
        ControlFlow::Continue(Self::disconnected(factory))
    }
}
