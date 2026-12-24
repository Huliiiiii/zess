use anyhow::{Context, Result, ensure};
use zess_git::{DiffSide, DiffSource, patch::RawPatch};
use zess_text::diff::Selection;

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

    pub(in crate::pages) fn covers_patch_changes(
        &self,
        patch: &zess_protocol::resource::PagePatch,
    ) -> Option<bool> {
        use zess_git::patch::LineKind;
        let Content::Diff(preview) = &self.current().ok()?.content else {
            return None;
        };
        let mut changes = preview
            .diff
            .index
            .rows
            .iter()
            .enumerate()
            .filter_map(|(i, row)| {
                if matches!(row.kind, Some(LineKind::Addition | LineKind::Deletion))
                    && preview.diff.file_at(i)?.target == patch.target
                {
                    row.patch_row
                } else {
                    None
                }
            })
            .peekable();
        changes.peek()?;
        Some(changes.all(|line| patch.rows.iter().any(|range| range.contains(&line))))
    }

    pub(in crate::pages) fn patch_scope(&self) -> Option<&'static str> {
        if !self.has_interactive_focus() {
            return None;
        }
        let Content::Diff(preview) = &self.current().ok()?.content else {
            return None;
        };
        let DiffSource::Changes { side } = preview.diff.source.as_ref()? else {
            return None;
        };
        let index = &preview.diff.index;
        let selected = if let Some(text) = &preview.text
            && !text.patch_selected()
        {
            let mut target = None;
            let mut changed = false;
            for cursor in text.buffer().selections(super::PREVIEW_VIEW) {
                let rows = text.selected_rows(&cursor)?;
                let start = *rows.first()?;
                let end = *rows.last()?;
                let first = &preview.diff.file_at(start)?.target;
                if target.is_some_and(|target| target != first)
                    || &preview.diff.file_at(end)?.target != first
                {
                    return None;
                }
                target = Some(first);
                changed |= rows.iter().any(|&row| index.rows[row].block.is_some());
            }
            if !changed {
                return None;
            }
            crate::pages::live_diff::has_explicit_selection(text.buffer(), super::PREVIEW_VIEW)
        } else {
            let selected = !matches!(preview.selection, Selection::Block { .. });
            if !preview
                .selection
                .rows(index)?
                .any(|row| index.rows[row].block.is_some())
            {
                return None;
            }
            if selected {
                preview.diff.selected_patch_rows(&preview.selection).ok()?;
            }
            selected
        };
        Some(match (side, selected) {
            (DiffSide::Unstaged, true) => "git-selection-unstaged",
            (DiffSide::Staged, true) => "git-selection-staged",
            (DiffSide::Unstaged, false) => "git-preview-unstaged",
            (DiffSide::Staged, false) => "git-preview-staged",
        })
    }

    pub(in crate::pages) fn selected_patch(
        &self,
        revision: u64,
        hunk_side: Option<DiffSide>,
    ) -> Result<zess_protocol::resource::PagePatch> {
        let pane = self.current()?;
        let Content::Diff(preview) = &pane.content else {
            anyhow::bail!("staging requires a Git diff")
        };
        let Some(DiffSource::Changes { side }) = preview.diff.source else {
            anyhow::bail!("this diff cannot be staged")
        };
        let (file, rows) = if let Some(expected) = hunk_side {
            ensure!(
                side == expected,
                "the preview shows the other side of the change"
            );
            let index = &preview.diff.index;
            let mut selection = preview.patch_selection_at_cursor();
            ensure!(
                selection
                    .row()
                    .is_some_and(|row| index.rows[row].block.is_some()),
                "move the cursor onto a Git hunk"
            );
            selection.select_block(index);
            preview.diff.selected_patch_rows(&selection)?
        } else if let Some(text) = &preview.text
            && !text.patch_selected()
        {
            let mut file = None;
            let mut rows = Vec::new();
            for cursor in text.buffer().selections(super::PREVIEW_VIEW) {
                let raw = text
                    .selected_rows(&cursor)
                    .context("selected rows have no patch identity")?;
                // A split selection can skip edits that belong only to the other column.
                for group in raw.chunk_by(|a, b| *a + 1 == *b) {
                    let first = group[0];
                    let last = group[group.len() - 1];
                    let candidate = preview
                        .diff
                        .file_at(first)
                        .context("selected line has no Git file")?;
                    ensure!(
                        file.is_none_or(|file: &zess_git::FileDiff| file.target == candidate.target)
                            && preview
                                .diff
                                .file_at(last)
                                .is_some_and(|f| f.target == candidate.target),
                        "cannot stage a selection across files"
                    );
                    file = Some(candidate);
                    let index = &preview.diff.index.rows;
                    let start = index[first]
                        .patch_row
                        .context("selection has no patch start")?;
                    let end = index[last]
                        .patch_row
                        .context("selection has no patch end")?;
                    rows.push(start..=end);
                }
            }
            rows.dedup();
            (file.context("this diff has no selected text lines")?, rows)
        } else {
            preview.diff.selected_patch_rows(&preview.selection)?
        };
        RawPatch::parse(&file.raw)?.selection(side, &rows)?;
        Ok(zess_protocol::resource::PagePatch {
            revision,
            target: file.target.clone(),
            side,
            rows,
        })
    }

    pub(in crate::pages) fn advance_patch_selection(&mut self, side: DiffSide) {
        if !self.has_interactive_focus() {
            return;
        }
        if let Some(pane) = self.panes.get_mut(self.active)
            && let Content::Diff(preview) = &mut pane.content
            && preview.diff.source == Some(DiffSource::Changes { side })
        {
            preview.advance_patch_selection(side);
        }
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
