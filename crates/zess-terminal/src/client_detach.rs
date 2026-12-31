use std::time::Instant;

use anyhow::{Context, Result, ensure};
use crossterm::event::KeyCode;
use zess_plugin::{ConfirmationAction, HostRequest, RestartTarget};
use zess_protocol::{
    ClientMessage, CommandAction, CommandTarget, RestartPlan, ServerInstanceId, SessionId,
    SessionStatus, workspace_view::WorkspaceView,
};

use super::{
    ClientConnection, Connection, ConnectionFactory, EXIT_NOTICE_TIMEOUT, ReceivedInput,
    RemoteStateCache, RestartLauncher,
    confirmation::{confirmation_action, render_confirmation},
    editor::ClientEditor,
    workbench,
};

pub(super) struct ResumeClient {
    pub(super) session: SessionId,
    pub(super) client_id: String,
}

pub(super) enum Restart {
    Client {
        launch: RestartLauncher,
        factory: Box<dyn ConnectionFactory>,
        resume: ResumeClient,
    },
    Session {
        launch: RestartLauncher,
        plan: RestartPlan,
    },
}

impl Restart {
    pub(super) fn launch(self) -> Result<Option<(ClientConnection, ResumeClient)>> {
        match self {
            Self::Client {
                launch,
                factory,
                resume,
            } => match launch(RestartPlan::Client) {
                Ok(()) => Ok(None),
                Err(error) => Ok(Some((ClientConnection::Failed { factory, error }, resume))),
            },
            Self::Session { launch, plan } => {
                launch(plan)?;
                Ok(None)
            }
        }
    }
}

pub(super) enum ClientExit {
    Quit,
    Switch(Box<dyn ConnectionFactory>),
    Restart(Restart),
}

pub(super) struct PendingRestart {
    target: RestartTarget,
    resume: ResumeClient,
    instance: ServerInstanceId,
    deadline: Option<Instant>,
    launch: RestartLauncher,
}

impl PendingRestart {
    pub(super) fn prepare(
        target: RestartTarget,
        connection: &ClientConnection,
        remote: &RemoteStateCache,
        client_id: Option<&str>,
    ) -> Result<Self> {
        let client_id = client_id.context("Restart requires a standalone terminal client")?;
        let launch = connection
            .factory()
            .context("Workspace unavailable")?
            .prepare_restart(&remote.session_id, client_id)?;
        Ok(Self {
            target,
            resume: ResumeClient {
                session: remote.session_id.clone(),
                client_id: client_id.to_owned(),
            },
            instance: remote.server_instance.clone(),
            deadline: None,
            launch,
        })
    }
}

pub(super) enum LeaveTarget {
    Detach,
    Switch(Box<dyn ConnectionFactory>),
    Restart(PendingRestart),
}

impl LeaveTarget {
    fn notice(
        &self,
        workbench: &workbench::Workbench,
        state: &zess_protocol::SessionSnapshot,
        saved: Option<&WorkspaceView>,
    ) -> Option<String> {
        match self {
            Self::Restart(restart) if restart.target == RestartTarget::Client => {
                workbench.restart_client_notice(state, saved)
            }
            _ => workbench.leave_notice(state),
        }
    }
}

pub(super) enum ClientDetach {
    Idle,
    Recovering,
    Confirming(PendingRestart),
    Waiting(LeaveTarget),
    Sent(LeaveTarget),
}

impl ClientDetach {
    pub(super) const fn requested(&self) -> bool {
        !matches!(self, Self::Idle | Self::Recovering)
    }

    pub(super) const fn leaving(&self) -> bool {
        matches!(self, Self::Waiting(_) | Self::Sent(_))
    }

    pub(super) const fn sent_on_connection(&self) -> bool {
        matches!(self, Self::Sent(_))
    }

    pub(super) const fn awaiting_detach_reply(&self) -> bool {
        matches!(
            self,
            Self::Sent(LeaveTarget::Detach | LeaveTarget::Switch(_))
        )
    }

    pub(super) const fn blocks_input(&self) -> bool {
        self.sent_on_connection() || self.restart_deadline().is_some() || self.recovering()
    }

    pub(super) const fn recovering(&self) -> bool {
        matches!(self, Self::Recovering)
    }

    const fn restart_deadline(&self) -> Option<Instant> {
        match self {
            Self::Sent(LeaveTarget::Restart(restart))
            | Self::Waiting(LeaveTarget::Restart(restart)) => restart.deadline,
            _ => None,
        }
    }

    pub(super) fn abandon_unconfirmed_restart(&mut self) {
        if self.restart_deadline().is_some() {
            // Keep the current client and its operation sequences until it attaches again.
            *self = Self::Recovering;
        }
    }

    pub(super) fn render_restart_notice(
        &self,
        frame: &mut zess_ui::Frame,
        editor: &ClientEditor,
    ) -> Option<SessionStatus> {
        let message = match self {
            Self::Confirming(_) => {
                return Some(
                    render_confirmation(
                        frame,
                        editor.confirmation_keys(),
                        "Restart this session?",
                        Some("Restores documents and layout; undo history is lost."),
                    )
                    .into(),
                );
            }
            Self::Waiting(LeaveTarget::Restart(_)) => {
                return Some(
                    format!(
                        "Synchronizing before restart… ({} to cancel)",
                        zess_ui::KeyLabel("Esc")
                    )
                    .into(),
                );
            }
            Self::Sent(LeaveTarget::Restart(_)) => "Waiting for restart approval…",
            _ => return None,
        };
        Some(message.into())
    }

    pub(super) fn request(
        &mut self,
        workbench: &workbench::Workbench,
        state: &zess_protocol::SessionSnapshot,
        target: LeaveTarget,
    ) -> std::result::Result<(), String> {
        if let Some(notice) = target.notice(workbench, state, None) {
            return Err(notice);
        }
        if !self.requested() {
            *self = match target {
                LeaveTarget::Restart(restart) if restart.target == RestartTarget::Session => {
                    Self::Confirming(restart)
                }
                target => Self::Waiting(target),
            };
        }
        Ok(())
    }

    pub(super) fn handle_restart_input(
        &mut self,
        input: &ReceivedInput,
        replay: bool,
        editor: &ClientEditor,
    ) -> bool {
        if let Self::Waiting(LeaveTarget::Restart(_)) = self
            && matches!(input, ReceivedInput::Key(key) if key.code == KeyCode::Esc)
        {
            self.cancel();
            return true;
        }
        if !matches!(self, Self::Confirming(_)) {
            return false;
        }
        if replay {
            // Input queued before the prompt appeared cannot confirm a destructive restart.
            self.cancel();
            return false;
        }
        if let ReceivedInput::Key(key) = input {
            match confirmation_action(editor.confirmation_keys(), *key) {
                Some(ConfirmationAction::Cancel) => self.cancel(),
                Some(ConfirmationAction::Confirm) => {
                    if let Self::Confirming(restart) = std::mem::replace(self, Self::Idle) {
                        *self = Self::Waiting(LeaveTarget::Restart(restart));
                    }
                }
                None => {}
            }
        }
        true
    }

    pub(super) fn cancel(&mut self) {
        if matches!(self, Self::Confirming(_) | Self::Waiting(_)) {
            *self = Self::Idle;
        }
    }

    pub(super) fn reattached(&mut self) {
        if self.recovering() {
            *self = Self::Idle;
        } else if self.sent_on_connection()
            && let Self::Sent(target) = std::mem::replace(self, Self::Idle)
        {
            *self = Self::Waiting(target);
        }
    }

    pub(super) fn send_if_ready(
        &mut self,
        active: &mut Connection,
        workbench: &workbench::Workbench,
        state: &zess_protocol::SessionSnapshot,
        ready: Option<&WorkspaceView>,
    ) -> Result<Option<String>> {
        let Self::Waiting(target) = self else {
            return Ok(None);
        };
        if let Some(notice) = target.notice(workbench, state, ready) {
            self.cancel();
            return Ok(Some(notice));
        }
        if ready.is_some() {
            let message = match target {
                LeaveTarget::Restart(restart) => ClientMessage::Restart {
                    target: restart.target,
                    expected_session: restart.resume.session.clone(),
                    expected_instance: restart.instance.clone(),
                },
                LeaveTarget::Switch(_) | LeaveTarget::Detach => ClientMessage::Detach,
            };
            active.send(&message)?;
            if let LeaveTarget::Restart(restart) = target {
                // Reattaching can replay the request but cannot renew its deadline.
                let timeout = match restart.target {
                    RestartTarget::Client => EXIT_NOTICE_TIMEOUT,
                    RestartTarget::Session => std::time::Duration::from_secs(30),
                };
                restart
                    .deadline
                    .get_or_insert_with(|| Instant::now() + timeout);
            }
            if let Self::Waiting(target) = std::mem::replace(self, Self::Idle) {
                *self = Self::Sent(target);
            }
        }
        Ok(None)
    }

    pub(super) fn check_restart_timeout(&self, now: Instant) -> Result<()> {
        if let Some(deadline) = self.restart_deadline() {
            ensure!(
                now < deadline,
                "Timed out waiting for the server. The restart outcome is unknown."
            );
        }
        Ok(())
    }

    pub(super) fn restart_denied(&mut self) -> Result<()> {
        ensure!(
            matches!(self, Self::Sent(LeaveTarget::Restart(_))),
            "unexpected restart denial"
        );
        *self = Self::Idle;
        Ok(())
    }

    pub(super) fn restart_ready(
        &mut self,
        plan: RestartPlan,
        mut connection: ClientConnection,
    ) -> Result<ClientExit> {
        let Self::Sent(LeaveTarget::Restart(restart)) = std::mem::replace(self, Self::Idle) else {
            anyhow::bail!("unexpected restart approval");
        };
        ensure!(connection.attached(), "restart approval before attachment");
        let launch = restart.launch;
        let action = match (restart.target, plan) {
            (RestartTarget::Client, RestartPlan::Client) => {
                let ClientConnection::Live { factory, .. } = connection else {
                    unreachable!("an attached connection holds the live transport")
                };
                Restart::Client {
                    launch,
                    factory,
                    resume: restart.resume,
                }
            }
            (RestartTarget::Session, plan @ RestartPlan::Session { .. }) => {
                connection.wait_for_server_exit()?;
                Restart::Session { launch, plan }
            }
            _ => anyhow::bail!("server approved a different restart target"),
        };
        Ok(ClientExit::Restart(action))
    }

    pub(super) fn complete(
        &mut self,
        disposition: zess_protocol::ClientExitDisposition,
        connection: &mut ClientConnection,
    ) -> Result<ClientExit> {
        if disposition == zess_protocol::ClientExitDisposition::Stopping {
            connection.wait_for_server_exit()?;
        }
        let next = match std::mem::replace(self, Self::Idle) {
            Self::Waiting(LeaveTarget::Switch(factory))
            | Self::Sent(LeaveTarget::Switch(factory)) => ClientExit::Switch(factory),
            _ => ClientExit::Quit,
        };
        Ok(next)
    }
}

pub(super) enum OfflineExit {
    Quit,
    StopServer,
}

impl OfflineExit {
    pub(super) fn for_action(
        action: &CommandAction,
        workbench: &workbench::Workbench,
        state: &zess_protocol::SessionSnapshot,
    ) -> Option<Self> {
        match action {
            CommandAction::StopSession { .. } => Some(Self::StopServer),
            CommandAction::Request {
                target,
                request: HostRequest::Action { name, .. },
            } if name == "quit" => match target {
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
