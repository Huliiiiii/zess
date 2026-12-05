use anyhow::{Context, Result};
use zess_plugin::HostRequest;
use zess_protocol::{ClientMessage, CommandAction, CommandTarget};

use super::{ClientConnection, Connection, ConnectionFactory, workbench};

pub(super) enum LeaveTarget {
    Detach,
    Switch(Box<dyn ConnectionFactory>),
}

pub(super) enum ClientDetach {
    Idle,
    Waiting(LeaveTarget),
    Sent(LeaveTarget),
}

impl ClientDetach {
    pub(super) const fn requested(&self) -> bool {
        !matches!(self, Self::Idle)
    }

    pub(super) const fn blocks_input(&self) -> bool {
        matches!(self, Self::Sent(_))
    }

    pub(super) fn request(
        &mut self,
        workbench: &workbench::Workbench,
        state: &zess_protocol::SessionSnapshot,
        target: LeaveTarget,
    ) -> std::result::Result<(), String> {
        if let Some(notice) = workbench.leave_notice(state) {
            return Err(notice);
        }
        if !self.requested() {
            *self = Self::Waiting(target);
        }
        Ok(())
    }

    pub(super) fn cancel(&mut self) {
        if matches!(self, Self::Waiting(_)) {
            *self = Self::Idle;
        }
    }

    pub(super) fn reattached(&mut self) {
        if self.blocks_input()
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
        ready: bool,
    ) -> Result<Option<String>> {
        if !matches!(self, Self::Waiting(_)) {
            return Ok(None);
        }
        if let Some(notice) = workbench.leave_notice(state) {
            self.cancel();
            return Ok(Some(notice));
        }
        if ready {
            active.send(&ClientMessage::Detach)?;
            if let Self::Waiting(target) = std::mem::replace(self, Self::Idle) {
                *self = Self::Sent(target);
            }
        }
        Ok(None)
    }

    pub(super) fn complete(
        self,
        disposition: zess_protocol::ClientExitDisposition,
        connection: &mut ClientConnection,
    ) -> Result<Option<Box<dyn ConnectionFactory>>> {
        if disposition == zess_protocol::ClientExitDisposition::Stopping {
            connection
                .active_mut()
                .context("server exit has no connection")?
                .wait_for_server_exit()?;
        }
        let next = match self {
            Self::Waiting(LeaveTarget::Switch(factory))
            | Self::Sent(LeaveTarget::Switch(factory)) => Some(factory),
            Self::Idle | Self::Waiting(LeaveTarget::Detach) | Self::Sent(LeaveTarget::Detach) => {
                None
            }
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
