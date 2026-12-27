use anyhow::{Context, Result, ensure};
use zess_git::{DiffSide, DiffSource};
use zess_plugin::review::{ReviewQuote, ReviewSource};

use super::diff_preview::DiffPreview;
use super::{Content, Pane, PreviewPublication, Previews};

pub(in crate::pages) enum PreviewSource {
    Directory {
        path: String,
    },
    Worktree {
        path: String,
        line: usize,
    },
    Commit {
        commit: String,
        path: String,
        line: usize,
    },
}

impl Previews {
    fn current(&self) -> Result<&Pane> {
        let pane = self.panes.get(self.active).context("no active preview")?;
        ensure!(
            matches!(self.publication, PreviewPublication::Ready) && !pane.loading,
            "wait for the current preview to finish loading"
        );
        Ok(pane)
    }

    pub(in crate::pages) fn review_quote(&self, workspace: &str) -> Result<ReviewQuote> {
        ensure!(
            self.has_interactive_focus(),
            "Focus the source preview to comment"
        );
        let pane = self.current()?;
        match &pane.content {
            Content::Text {
                buffer,
                snapshot: Some(id),
            } => buffer.quote_snapshot(super::PREVIEW_VIEW, id),
            Content::Text {
                buffer,
                snapshot: None,
            } => {
                let path =
                    crate::documents::workspace_relative_document_path(workspace, &pane.path)
                        .unwrap_or_else(|| pane.path.as_str().into());
                let source = ReviewSource::Worktree {
                    path: path.into_owned().into(),
                };
                buffer.review_quote(super::PREVIEW_VIEW, source, None)
            }
            Content::Diff(preview) => {
                let text = preview
                    .text
                    .as_ref()
                    .context("No Git source text available")?;
                text.review_quote(&preview.diff, &preview.selection)
            }
            Content::Rows { .. } => anyhow::bail!("This preview has no source text"),
        }
    }

    pub(in crate::pages) fn file_references(&self) -> Option<(Option<String>, Vec<String>)> {
        if !self.focused {
            return None;
        }
        let pane = self.current().ok()?;
        let (path, buffer) = match &pane.content {
            Content::Text { buffer, .. } => (pane.path.as_str(), buffer.as_ref()),
            Content::Diff(preview) => {
                let text = preview.text.as_ref()?;
                let path = text
                    .cursor_raw_row()
                    .and_then(|row| preview.diff.source_path(row, Some(text.side)));
                (path.unwrap_or(&pane.path), text.buffer())
            }
            Content::Rows { .. } => return None,
        };
        Some((
            (!path.is_empty()).then(|| path.to_owned()),
            buffer.file_references(super::PREVIEW_VIEW),
        ))
    }

    pub(in crate::pages) fn source(&self) -> Result<PreviewSource> {
        let pane = self.current()?;
        let (path, line) = match &pane.content {
            Content::Text {
                buffer,
                snapshot: Some(id),
            } => {
                return Ok(PreviewSource::Commit {
                    commit: id.commit.clone(),
                    path: id.path.clone(),
                    line: buffer.view(super::PREVIEW_VIEW).cursor().0,
                });
            }
            Content::Text {
                buffer,
                snapshot: None,
            } => (
                pane.path.clone(),
                buffer.view(super::PREVIEW_VIEW).cursor().0,
            ),
            Content::Rows {
                scope: "directory", ..
            } => {
                return Ok(PreviewSource::Directory {
                    path: pane.path.clone(),
                });
            }
            Content::Rows { .. } => anyhow::bail!("preview has no source"),
            Content::Diff(preview) => {
                let row = if let Some(text) = &preview.text
                    && !text.patch_selected()
                {
                    text.cursor_raw_row()
                } else {
                    preview.selection.row()
                }
                .context("this diff has no selected source line")?;
                let line = preview.diff.index.rows[row]
                    .source_line
                    .context("this diff has no selected source line")?;
                let Some(source) = &preview.diff.source else {
                    ensure!(!pane.path.is_empty(), "preview has no source path");
                    return Ok(PreviewSource::Worktree {
                        path: pane.path.clone(),
                        line,
                    });
                };
                let file = preview
                    .diff
                    .file_at(row)
                    .context("this diff has no Git source")?;
                match source {
                    DiffSource::Commit { .. } => {
                        let side = preview.text.as_ref().map(|text| text.side);
                        let source = preview
                            .diff
                            .commit_line(row, side)
                            .context("no source for this revision")?;
                        return Ok(PreviewSource::Commit {
                            commit: source.commit.into(),
                            path: source.path.into(),
                            line: source.line,
                        });
                    }
                    DiffSource::Changes {
                        side: DiffSide::Staged,
                    } => {
                        ensure!(
                            !self.panes.iter().any(|p| p.interactive && p.loading),
                            "wait for Git previews to finish loading"
                        );
                        let mut line = line;
                        for other in &self.panes {
                            if let Content::Diff(preview) = &other.content
                                && preview.diff.source
                                    == Some(DiffSource::Changes {
                                        side: DiffSide::Unstaged,
                                    })
                            {
                                line = preview.diff.map_old_line(Some(&file.target), line);
                            }
                        }
                        (file.target.path.clone(), line)
                    }
                    DiffSource::Changes { .. } => (file.target.path.clone(), line),
                }
            }
        };
        ensure!(!path.is_empty(), "preview has no source path");
        Ok(PreviewSource::Worktree { path, line })
    }

    pub(super) fn diff_view(
        &mut self,
    ) -> Option<(&mut DiffPreview, &mut zess_text::PreviewViewport)> {
        let pane = self.panes.get_mut(self.active)?;
        if let Content::Diff(diff) = &mut pane.content {
            Some((diff, &mut pane.viewport))
        } else {
            None
        }
    }

    pub(in crate::pages) fn begin_search(&mut self, forward: bool) -> bool {
        let Some((diff, viewport)) = self.diff_view() else {
            return false;
        };
        diff.begin_search(viewport, forward);
        true
    }

    pub(in crate::pages) fn search(&mut self, pattern: &str) -> Result<bool> {
        let Some((diff, viewport)) = self.diff_view() else {
            return Ok(false);
        };
        diff.search(viewport, pattern)
    }

    pub(in crate::pages) fn cancel_search(&mut self) {
        if let Some((diff, viewport)) = self.diff_view() {
            diff.cancel_search(viewport);
        }
    }

    pub(in crate::pages) fn accept_search(&mut self) {
        if let Some((diff, _)) = self.diff_view() {
            diff.accept_search();
        }
    }

    pub(in crate::pages) fn repeat_search(&mut self, pattern: &str, forward: bool) -> Result<bool> {
        let Some((diff, _)) = self.diff_view() else {
            return Ok(false);
        };
        diff.repeat_search(pattern, forward)
    }
}
