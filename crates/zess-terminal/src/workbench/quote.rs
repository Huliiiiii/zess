use zess_plugin::{SelectedLines, SourceRevision};

use super::*;

impl Workbench {
    pub(crate) fn selected_lines(&self, state: &SessionSnapshot) -> Result<SelectedLines> {
        ensure!(
            self.active_draft().is_none()
                && !self.editor.help_focused()
                && !self.git_sidebar_focused(),
            "Focus a source file or diff"
        );
        match self.active_surface() {
            PaneSurface::Page => return self.pages.selected_lines(),
            PaneSurface::Comparison | PaneSurface::ProjectDiff => return self.git_selected_lines(),
            PaneSurface::PendingComparison => {
                anyhow::bail!("Wait for the Git comparison to finish")
            }
            PaneSurface::EditorDocument(_)
            | PaneSurface::Document { .. }
            | PaneSurface::Excerpts(_) => {}
            PaneSurface::Hidden | PaneSurface::Manager(_) | PaneSurface::GitSidebar => {
                anyhow::bail!("Focus a source file or diff")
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
            BufferKind::Snapshot { id, .. } => text.selected_snapshot_lines(pane.view_id, id),
            BufferKind::Text { path: Some(path) } => {
                let path =
                    crate::documents::workspace_relative_document_path(&state.workspace_root, path)
                        .context("The document must belong to this workspace")?;
                let source = SourceRevision::Document {
                    path: path.into_owned().into(),
                };
                text.selected_lines(pane.view_id, source, None)
            }
            _ => anyhow::bail!("The document has no source file"),
        }
    }
}
