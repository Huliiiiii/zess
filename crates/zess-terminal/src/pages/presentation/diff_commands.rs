use anyhow::{Context, Result, ensure};
use zess_git::{DiffSide, DiffSource, patch::RawPatch};
use zess_text::{TextPromptKind, diff::Presentation};

use super::{Content, DiffPreview, Pane, PreviewPublication, Previews, Selection};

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

pub(super) struct Search {
    forward: bool,
    selection: Selection,
    scroll: usize,
    horizontal_scroll: usize,
    follow_selection: bool,
    show_search_match: bool,
}

impl Search {
    pub(super) fn kind(&self) -> TextPromptKind {
        if self.forward {
            TextPromptKind::SearchForward
        } else {
            TextPromptKind::SearchBackward
        }
    }
}

impl DiffPreview {
    pub(super) fn cancel_search(&mut self, viewport: &mut zess_text::PreviewViewport) {
        if let Some(search) = self.search.take() {
            self.selection = search.selection;
            self.follow_selection = search.follow_selection;
            self.show_search_match = search.show_search_match;
            viewport.scroll = search.scroll;
            viewport.horizontal_scroll = search.horizontal_scroll;
        }
    }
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

    pub(in crate::pages) fn file_references(&self) -> Option<(Option<String>, Vec<String>)> {
        if !self.focused {
            return None;
        }
        let pane = self.current().ok()?;
        let (path, buffer) = match &pane.content {
            Content::Text { buffer, .. } => (pane.path.as_str(), buffer),
            Content::Diff(preview) => {
                let text = preview.text.as_ref()?;
                let path = text.cursor_raw_row().and_then(|row| {
                    let target = &preview.diff.file_at(row)?.target;
                    let metadata = &preview.diff.index.rows[row];
                    if metadata.new_line.is_none() && metadata.old_line.is_some() {
                        Some(target.original_path.as_deref().unwrap_or(&target.path))
                    } else {
                        Some(target.path.as_str())
                    }
                });
                (path.unwrap_or(&pane.path), &text.buffer)
            }
            Content::Rows { .. } => return None,
        };
        Some((
            (!path.is_empty()).then(|| path.to_owned()),
            buffer.file_references(super::PREVIEW_VIEW),
        ))
    }

    pub(in crate::pages) fn selected_patch(
        &self,
        revision: u64,
    ) -> Result<zess_protocol::resource::PagePatch> {
        let pane = self.current()?;
        let Content::Diff(preview) = &pane.content else {
            anyhow::bail!("staging requires a Git diff")
        };
        let Some(DiffSource::Changes { side }) = preview.diff.source else {
            anyhow::bail!("this diff cannot be staged")
        };
        let (file, rows) = if let Some(text) = &preview.text
            && !text.patch_selected()
        {
            let mut file = None;
            let mut rows = Vec::new();
            for cursor in text.buffer.selections(super::PREVIEW_VIEW) {
                let selection = text
                    .patch_selection_for(&preview.diff, &cursor)
                    .context("selected rows have no patch identity")?;
                let (candidate, selected) = preview
                    .diff
                    .selected_patch_rows(Presentation::Raw, &selection)?;
                ensure!(
                    file.is_none_or(|file: &zess_git::FileDiff| file.target == candidate.target),
                    "cannot stage a selection across files"
                );
                file = Some(candidate);
                rows.extend(selected);
            }
            rows.dedup();
            (file.context("this diff has no selected text lines")?, rows)
        } else {
            preview
                .diff
                .selected_patch_rows(preview.presentation, &preview.selection)?
        };
        RawPatch::parse(&file.raw)?.selection(side, &rows)?;
        Ok(zess_protocol::resource::PagePatch {
            revision,
            target: file.target.clone(),
            side,
            rows,
        })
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
                    preview
                        .selection
                        .row()
                        .and_then(|row| preview.diff.raw_row(preview.presentation, row))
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
                    DiffSource::Commit { commit } => {
                        return Ok(PreviewSource::Commit {
                            commit: commit.clone(),
                            path: file.target.path.clone(),
                            line,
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

    fn diff_view(&mut self) -> Option<(&mut DiffPreview, &mut zess_text::PreviewViewport)> {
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
        diff.search = Some(Search {
            forward,
            selection: diff.selection.clone(),
            scroll: viewport.scroll,
            horizontal_scroll: viewport.horizontal_scroll,
            follow_selection: diff.follow_selection,
            show_search_match: diff.show_search_match,
        });
        true
    }

    pub(in crate::pages) fn search(&mut self, pattern: &str) -> Result<bool> {
        let Some((diff, viewport)) = self.diff_view() else {
            return Ok(false);
        };
        let Some(search) = &diff.search else {
            return Ok(false);
        };
        diff.selection.clone_from(&search.selection);
        viewport.scroll = search.scroll;
        viewport.horizontal_scroll = search.horizontal_scroll;
        diff.follow_selection = search.follow_selection;
        diff.show_search_match = false;
        if pattern.is_empty() {
            return Ok(false);
        }
        let found = diff.diff.search(
            diff.presentation,
            pattern,
            diff.selection.row(),
            search.forward,
        )?;
        if let Some(found) = found {
            diff.selection.set_head(Some(found));
            diff.follow_selection = true;
            diff.show_search_match = true;
        }
        Ok(found.is_some())
    }

    pub(in crate::pages) fn cancel_search(&mut self) {
        if let Some((diff, viewport)) = self.diff_view() {
            diff.cancel_search(viewport);
        }
    }

    pub(in crate::pages) fn accept_search(&mut self) {
        if let Some((diff, _)) = self.diff_view() {
            diff.search = None;
        }
    }

    pub(in crate::pages) fn repeat_search(&mut self, pattern: &str, forward: bool) -> Result<bool> {
        let Some((diff, _)) = self.diff_view() else {
            return Ok(false);
        };
        if pattern.is_empty() {
            return Ok(false);
        }
        let found = diff
            .diff
            .search(diff.presentation, pattern, diff.selection.row(), forward)?;
        if let Some(found) = found {
            diff.selection.set_head(Some(found));
            diff.follow_selection = true;
            diff.show_search_match = true;
        }
        Ok(found.is_some())
    }
}
