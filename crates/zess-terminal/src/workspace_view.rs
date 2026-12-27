use anyhow::Result;
use zess_protocol::{ClientMessage, workspace_view::WorkspaceView};

use crate::Connection;

#[derive(Default)]
pub(crate) enum WorkspaceViewSync {
    #[default]
    Unsaved,
    Saved(WorkspaceView),
    Saving(WorkspaceView),
}

impl WorkspaceViewSync {
    pub(crate) fn attach(&mut self, saved: Option<WorkspaceView>) {
        *self = saved.map_or(Self::Unsaved, Self::Saved);
    }

    pub(crate) fn is_saved(&self, current: &WorkspaceView) -> bool {
        matches!(self, Self::Saved(saved) if saved == current)
    }

    // Publication removes the corresponding prefix from the session's saved view.
    // Invalidate the local copy even if later drafts have identical text.
    pub(crate) fn begin_review_publication(
        &mut self,
        drafts: &[zess_plugin::review::ReviewDraft],
    ) -> bool {
        if matches!(self, Self::Saved(saved) if saved.review_drafts.starts_with(drafts)) {
            *self = Self::Unsaved;
            true
        } else {
            false
        }
    }

    /// Returns the current view only after the session has confirmed it.
    pub(crate) fn synchronize(
        &mut self,
        current: WorkspaceView,
        connection: &mut Connection,
    ) -> Result<Option<WorkspaceView>> {
        if self.is_saved(&current) {
            return Ok(Some(current));
        }
        if matches!(self, Self::Saving(_)) {
            return Ok(None);
        }
        connection.send(&ClientMessage::SaveWorkspaceView {
            view: current.clone(),
        })?;
        *self = Self::Saving(current);
        Ok(None)
    }

    pub(crate) fn acknowledge(&mut self) -> Result<()> {
        let Self::Saving(view) = self else {
            anyhow::bail!("unexpected workspace view confirmation");
        };
        *self = Self::Saved(std::mem::take(view));
        Ok(())
    }
}
