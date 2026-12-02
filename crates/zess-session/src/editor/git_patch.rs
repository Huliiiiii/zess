use anyhow::Result;
use serde_json::Value;

use super::{BufferId, NativeServices, Session, ViewId};

pub(super) enum PatchTarget {
    View { source: ViewId, buffer: BufferId },
    Subscription { buffer: BufferId },
}

pub(super) struct PendingPatch {
    operation_id: Option<String>,
    target: PatchTarget,
    task: zess_services::PatchTask,
    command: Option<String>,
}

impl PendingPatch {
    pub(super) const fn targets_page(&self, buffer: BufferId) -> bool {
        matches!(self.target, PatchTarget::Subscription { buffer: target } if target == buffer)
    }

    pub(super) const fn targets_view(&self, view: ViewId, buffer: BufferId) -> bool {
        matches!(self.target, PatchTarget::View { source, buffer: target } if source == view && target == buffer)
    }

    pub(super) fn publish_command(&self, status: &mut Value) {
        if let Some(command) = &self.command
            && status["git"]["write_command"].is_null()
        {
            status["git"]["write_command"] = command.clone().into();
        }
    }
}

impl Session {
    pub(super) fn start_git_index_update(
        &mut self,
        target: PatchTarget,
        start: impl FnOnce(&NativeServices) -> Result<zess_services::PatchTask>,
    ) -> Result<()> {
        anyhow::ensure!(
            self.client_state.git_patch.is_none(),
            "a Git index update is already running"
        );
        let task = start(&self.services.borrow())?;
        self.client_state.git_patch = Some(PendingPatch {
            operation_id: self.client_state.current_operation.clone(),
            target,
            command: task.command(),
            task,
        });
        if let Some(operation_id) = &self.client_state.current_operation {
            self.client_state
                .pending_operations
                .insert(operation_id.clone());
        }
        Ok(())
    }

    pub(super) fn start_git_patch(
        &mut self,
        target: PatchTarget,
        request: zess_git::PatchRequest,
    ) -> Result<()> {
        self.start_git_index_update(target, |services| {
            zess_git::patch::RawPatch::parse(&request.raw)?
                .selection(request.side, &request.rows)?;
            services.start_patch(request)
        })
    }

    pub(super) fn poll_git_patch(&mut self) -> bool {
        let Some(pending) = &mut self.client_state.git_patch else {
            return false;
        };
        let Some(result) = pending.task.poll() else {
            let command = pending.task.command();
            if command == pending.command {
                return false;
            }
            pending.command = command;
            if let PatchTarget::Subscription { buffer } = pending.target
                && let Err(error) = self.dispatch_patch_page(buffer, "render")
            {
                self.client_state.message = format!("Git patch status: {error:#}");
            }
            return true;
        };
        let pending = self.client_state.git_patch.take().unwrap();
        if let Some(operation_id) = pending.operation_id {
            let outcome = match &result {
                Ok(()) => zess_protocol::CommandOutcome::Applied,
                Err(error) => zess_protocol::CommandOutcome::Failed {
                    message: error.clone(),
                },
            };
            self.finish_operation(operation_id, outcome);
        }
        let message = match result {
            Ok(()) => "Git index updated".into(),
            Err(error) => error,
        };
        let refresh = match pending.target {
            PatchTarget::View { source, buffer }
                if self
                    .client_state
                    .views
                    .get(&source)
                    .is_some_and(|view| view.location.buffer == buffer) =>
            {
                self.dispatch(source, "refresh", Value::Null)
            }
            PatchTarget::Subscription { buffer } => self.dispatch_patch_page(buffer, "refresh"),
            PatchTarget::View { .. } => Ok(()),
        };
        if let Err(error) = refresh {
            self.client_state.message = format!("{message}; refresh: {error:#}");
            return true;
        }
        self.client_state.message = message;
        true
    }
}
