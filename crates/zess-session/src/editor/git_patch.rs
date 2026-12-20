use anyhow::Result;
use serde_json::{Value, json};

use super::{BufferId, NativeServices, Session, ViewId};

pub(super) enum PatchTarget {
    View { source: ViewId, buffer: BufferId },
    Subscription { buffer: BufferId },
}

pub(super) struct PendingPatch {
    operation_id: Option<String>,
    target: PatchTarget,
    refresh_paths: Vec<String>,
    task: zess_services::PatchTask,
    command: Option<String>,
    success_message: &'static str,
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
    pub(super) fn start_git_patch_task(
        &mut self,
        target: PatchTarget,
        refresh_paths: Vec<String>,
        success_message: &'static str,
        start: impl FnOnce(&NativeServices) -> Result<zess_services::PatchTask>,
    ) -> Result<()> {
        anyhow::ensure!(
            self.client_state.git_patch.is_none(),
            "a Git patch operation is already running"
        );
        let task = start(&self.services.borrow())?;
        self.client_state.git_patch = Some(PendingPatch {
            operation_id: self.client_state.current_operation.clone(),
            target,
            refresh_paths,
            command: task.command(),
            task,
            success_message,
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
        let refresh_paths = std::iter::once(request.path.clone())
            .chain(request.original_path.clone())
            .collect();
        self.start_git_patch_task(target, refresh_paths, "Git index updated", |services| {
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
                && let Err(error) = self.dispatch_patch_page(buffer, "render", Value::Null)
            {
                self.client_state.status =
                    zess_protocol::SessionStatus::from_error(&error.context("Git patch status"));
            }
            return true;
        };
        let pending = self.client_state.git_patch.take().unwrap();
        if let Some(operation_id) = pending.operation_id {
            let outcome = match &result {
                Ok(write) => match &write.git_worktree {
                    Ok(snapshot) => zess_protocol::CommandOutcome::GitUpdated {
                        scan: snapshot.scan,
                    },
                    Err(_) => zess_protocol::CommandOutcome::Applied,
                },
                Err(error) => zess_protocol::CommandOutcome::Failed {
                    error: zess_error::ErrorReport::capture(error),
                },
            };
            self.finish_operation(operation_id, outcome);
        }
        let (mut status, checkpoint) = match result {
            Ok(write) => {
                let mut status = zess_protocol::SessionStatus::from(pending.success_message);
                let checkpoint = match write.git_worktree.and_then(|mut snapshot| {
                    self.observe_git_write(&mut snapshot, &pending.refresh_paths)
                }) {
                    Ok(_) => true,
                    Err(error) => {
                        status.errors.push(zess_error::ErrorReport::capture(
                            &error.context("refresh Git status after applying patch"),
                        ));
                        false
                    }
                };
                (status, checkpoint)
            }
            Err(error) => (zess_protocol::SessionStatus::from_error(&error), false),
        };
        let refresh_event = if checkpoint { "tick" } else { "refresh" };
        let refresh = match pending.target {
            PatchTarget::View { source, buffer }
                if self
                    .client_state
                    .views
                    .get(&source)
                    .is_some_and(|view| view.location.buffer == buffer) =>
            {
                self.dispatch(source, refresh_event, Value::Null)
            }
            PatchTarget::Subscription { buffer } => {
                self.dispatch_patch_page(buffer, refresh_event, json!(pending.refresh_paths))
            }
            PatchTarget::View { .. } => Ok(()),
        };
        if let Err(error) = refresh {
            status.errors.push(zess_error::ErrorReport::capture(
                &error.context("refresh after Git patch"),
            ));
        }
        self.client_state.status = status;
        true
    }
}
