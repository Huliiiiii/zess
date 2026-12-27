use zess_plugin::review::{ReviewQuote, ReviewSource};

use super::*;

impl Workbench {
    pub(crate) fn review_quote(&self, state: &SessionSnapshot) -> Result<ReviewQuote> {
        ensure!(
            self.draft.is_none() && !self.editor.help_focused() && !self.git_sidebar_focused(),
            "Focus a source file or diff to comment"
        );
        match self.active_surface() {
            PaneSurface::Page => return self.pages.review_quote(),
            PaneSurface::Comparison | PaneSurface::ProjectDiff => return self.git_review_quote(),
            PaneSurface::PendingComparison => {
                anyhow::bail!("Wait for the Git comparison to finish")
            }
            PaneSurface::Fullscreen(_)
            | PaneSurface::Document { .. }
            | PaneSurface::ProjectEdits(_) => {}
            PaneSurface::Hidden | PaneSurface::Manager(_) | PaneSurface::GitSidebar => {
                anyhow::bail!("Focus a source file or diff to comment")
            }
        }
        let pane = self
            .active_document(state)
            .context("No active source document")?;
        let text = self
            .documents
            .text(pane.buffer_id)
            .context("Document has not loaded")?;
        let buffer = state
            .buffers
            .iter()
            .find(|buffer| buffer.id == pane.buffer_id)
            .context("No active source document")?;
        match &buffer.kind {
            BufferKind::Snapshot { id, .. } => text.quote_snapshot(pane.view_id, id),
            BufferKind::Text { path: Some(path) } => {
                let path =
                    crate::documents::workspace_relative_document_path(&state.workspace_root, path)
                        .context("The document must belong to this workspace")?;
                let source = ReviewSource::Document {
                    path: path.into_owned().into(),
                };
                text.review_quote(pane.view_id, source, None)
            }
            _ => anyhow::bail!("The document has no source file"),
        }
    }
}
