use anyhow::Result;
use serde_json::Value;

use super::{BufferId, Session, ViewId};

pub(super) enum PatchTarget {
    View { source: ViewId, buffer: BufferId },
    Subscription { buffer: BufferId },
}

pub(super) struct PendingPatch {
    operation_id: Option<String>,
    target: PatchTarget,
    task: zess_services::PatchTask,
}

impl Session {
    pub(super) fn start_git_patch(
        &mut self,
        target: PatchTarget,
        request: zess_git::PatchRequest,
    ) -> Result<()> {
        anyhow::ensure!(
            self.git_patch.is_none(),
            "a Git index update is already running"
        );
        let side = request.side;
        // Reject unsupported or empty selections before starting an index operation.
        zess_git::patch::RawPatch::parse(&request.raw)?.selection(side, &request.rows)?;
        let task = self.services.borrow().start_patch(request)?;
        self.git_patch = Some(PendingPatch {
            operation_id: self.current_operation.clone(),
            target,
            task,
        });
        if let Some(operation_id) = &self.current_operation {
            self.pending_operations.insert(operation_id.clone());
        }
        self.message = match side {
            zess_git::DiffSide::Staged => "Unstaging selected changes…",
            zess_git::DiffSide::Unstaged => "Staging selected changes…",
        }
        .into();
        Ok(())
    }

    pub(super) fn poll_git_patch(&mut self) -> bool {
        let Some(result) = self
            .git_patch
            .as_ref()
            .and_then(|pending| pending.task.poll())
        else {
            return false;
        };
        let pending = self.git_patch.take().unwrap();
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
                    .views
                    .get(&source)
                    .is_some_and(|view| view.location.buffer == buffer) =>
            {
                self.dispatch(source, "refresh", Value::Null)
            }
            PatchTarget::Subscription { buffer } => self.refresh_patch_page(buffer),
            PatchTarget::View { .. } => Ok(()),
        };
        if let Err(error) = refresh {
            self.message = format!("{message}; refresh: {error:#}");
            return true;
        }
        self.message = message;
        true
    }
}
