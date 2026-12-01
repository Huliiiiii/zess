use std::{ops::RangeInclusive, sync::mpsc, thread};

use anyhow::{Context, Result, ensure};
use zess_git::{DiffSide, DiffTarget, IndexIdentity, IndexSnapshot, LineChange, compare_lines};
use zess_plugin::PreviewArea;
use zess_protocol::{
    resource::{DocumentStage, GitComparison, PagePatch, StagedHunk},
    workspace_view::DocumentPane,
};
use zess_text::{PreviewViewport, TextBuffer, TextEffect};
use zess_ui::{CursorShape, Frame, FrameRow, MouseEvent, MouseKind, Span, fit};

use crate::documents::Documents;

use super::presentation::put_rows;

#[cfg(test)]
mod tests;

#[derive(Default)]
struct WorktreeHit {
    area: Option<PreviewArea>,
    gutter: usize,
    positions: Vec<Vec<usize>>,
    dragging: bool,
}

enum Source {
    Worktree(IndexIdentity),
    Staged {
        patch_revision: Option<u64>,
        hunks: Vec<StagedHunk>,
    },
}

#[derive(Clone, Copy, Default)]
enum Layout {
    #[default]
    Automatic,
    Stacked,
}

pub(crate) struct Editor {
    pub(crate) pane: DocumentPane,
    pub(super) primary: String,
    pub(super) fallback: bool,
    target: Option<DiffTarget>,
    source: Source,
    layout: Layout,
    index: TextBuffer,
    index_area: Option<PreviewArea>,
    viewport: PreviewViewport,
    worktree: WorktreeHit,
    changes: Vec<LineChange>,
    compared_version: Option<u64>,
    comparing: Option<mpsc::Receiver<(u64, Vec<LineChange>)>>,
}

fn span(text: impl Into<String>, style: &str) -> Span {
    Span {
        text: text.into(),
        style: style.into(),
        base_style: None,
    }
}

fn header(title: &str, width: usize) -> FrameRow {
    FrameRow {
        spans: vec![span(fit(title, width), "status")],
    }
}

fn number_line(row: &mut FrameRow, line: usize, width: usize, mark: Option<(char, &str)>) {
    if width == 0 {
        return;
    }
    let (glyph, style) = mark.unwrap_or((' ', "linenr"));
    row.spans.insert(
        0,
        span(
            format!("{:>digits$}{glyph} ", line + 1, digits = width - 2),
            style,
        ),
    );
}

fn gutter_width(lines: usize, width: usize) -> usize {
    let gutter = lines.to_string().len() + 2;
    if gutter < width { gutter } else { 0 }
}

fn original_line(changes: &[LineChange], line: usize) -> usize {
    let i = changes.partition_point(|change| {
        change.modified.end < line || (!change.modified.is_empty() && change.modified.end == line)
    });
    if let Some(change) = changes.get(i)
        && (change.modified.contains(&line) || change.modified.start == line)
    {
        return change.original.start
            + (line - change.modified.start).min(change.original.len().saturating_sub(1));
    }
    i.checked_sub(1).map_or(line, |i| {
        let change = &changes[i];
        let offset = line - change.modified.end;
        change.original.end + offset
    })
}

impl Editor {
    pub(crate) fn new(pane: DocumentPane, primary: String, baseline: IndexSnapshot) -> Self {
        Self::new_comparison(
            pane,
            primary,
            None,
            Source::Worktree(baseline.index),
            &baseline.text,
        )
    }

    fn new_comparison(
        pane: DocumentPane,
        primary: String,
        target: Option<DiffTarget>,
        source: Source,
        baseline: &str,
    ) -> Self {
        let mut index = TextBuffer::new(baseline);
        index.set_readonly(true);
        Self {
            pane,
            primary,
            fallback: false,
            target,
            source,
            layout: Layout::default(),
            index,
            index_area: None,
            viewport: PreviewViewport::default(),
            worktree: WorktreeHit::default(),
            changes: Vec::new(),
            compared_version: None,
            comparing: None,
        }
    }

    pub(crate) fn comparison(pane: DocumentPane, comparison: GitComparison) -> Self {
        let (target, source, baseline) = match comparison {
            GitComparison::Unstaged { target, baseline } => {
                (target, Source::Worktree(baseline.index), baseline.text)
            }
            GitComparison::Staged {
                target,
                baseline,
                patch_revision,
                hunks,
            } => (
                target,
                Source::Staged {
                    patch_revision,
                    hunks,
                },
                baseline,
            ),
        };
        Self::new_comparison(pane, String::new(), Some(target), source, &baseline)
    }

    pub(crate) fn target(&self) -> Option<(DiffSide, &DiffTarget)> {
        let side = match self.source {
            Source::Worktree(_) => DiffSide::Unstaged,
            Source::Staged { .. } => DiffSide::Staged,
        };
        Some((side, self.target.as_ref()?))
    }

    pub(crate) fn update_comparison(&mut self, pane: DocumentPane, comparison: GitComparison) {
        let mut editor = Self::comparison(pane, comparison);
        if self.target() == editor.target() {
            editor.layout = self.layout;
        }
        *self = editor;
    }

    pub(crate) fn toggle_layout(&mut self) {
        self.layout = match self.layout {
            Layout::Automatic => Layout::Stacked,
            Layout::Stacked => Layout::Automatic,
        };
    }

    pub(crate) fn set_baseline(&mut self, baseline: IndexSnapshot) {
        if !matches!(self.source, Source::Worktree(_)) {
            return;
        }
        if self.index.text() != baseline.text {
            self.index.replace_from_replica(&baseline.text);
            self.changes.clear();
            self.compared_version = None;
            self.comparing = None;
        }
        self.source = Source::Worktree(baseline.index);
    }

    pub(crate) fn poll_comparison(&mut self, documents: &Documents) -> bool {
        let Some(document) = documents.text(self.pane.buffer_id) else {
            return false;
        };
        let version = document.version();
        let mut changed = false;
        if let Some(receiver) = &self.comparing {
            match receiver.try_recv() {
                Ok((compared_version, changes)) => {
                    self.comparing = None;
                    self.compared_version = Some(compared_version);
                    self.changes = changes;
                    changed = true;
                }
                Err(mpsc::TryRecvError::Empty) => return false,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.comparing = None;
                }
            }
        }
        if self.compared_version != Some(version) {
            let original = self.index.text();
            let modified = document.text();
            let (send, receive) = mpsc::channel();
            self.comparing = Some(receive);
            thread::spawn(move || {
                let _ = send.send((version, compare_lines(&original, &modified)));
            });
        }
        changed
    }

    fn selected_lines(&self, documents: &Documents) -> Result<Vec<RangeInclusive<usize>>> {
        let DocumentPane { buffer_id, view_id } = self.pane;
        let document = documents
            .text(buffer_id)
            .context("document has not loaded")?;
        let lines: Vec<RangeInclusive<usize>> = document
            .selections(view_id)
            .into_iter()
            .map(|cursor| cursor.row.min(cursor.anchor_row)..=cursor.row.max(cursor.anchor_row))
            .collect();
        ensure!(!lines.is_empty(), "select lines in the Git comparison");
        Ok(lines)
    }

    pub(crate) fn stage(&self, documents: &mut Documents) -> Result<()> {
        let Source::Worktree(index) = &self.source else {
            anyhow::bail!("use the unstage-hunk command in a staged comparison");
        };
        let lines = self.selected_lines(documents)?;
        documents.stage(
            self.pane.buffer_id,
            DocumentStage {
                index: index.clone(),
                lines,
            },
        )
    }

    pub(crate) fn staged_patch(&self, documents: &Documents) -> Result<PagePatch> {
        let Source::Staged {
            patch_revision,
            hunks,
        } = &self.source
        else {
            anyhow::bail!("open a staged comparison to unstage a hunk");
        };
        let revision = patch_revision.context("No staged text hunks to unstage")?;
        let lines = self.selected_lines(documents)?;
        let mode = documents.mode(self.pane.buffer_id, self.pane.view_id);
        let mut rows = Vec::new();
        for hunk in hunks {
            let selected = lines
                .iter()
                .any(|line| line.start() <= hunk.lines.end() && hunk.lines.start() <= line.end());
            if !selected {
                continue;
            }
            if mode == Some("select") {
                ensure!(
                    hunk.lines
                        .clone()
                        .all(|line| lines.iter().any(|range| range.contains(&line))),
                    "select the entire staged hunk or move the cursor onto it in normal mode"
                );
            }
            rows.push(hunk.rows.clone());
        }
        ensure!(!rows.is_empty(), "select a staged hunk to unstage");
        Ok(PagePatch {
            revision,
            side: DiffSide::Staged,
            target: self.target.clone().unwrap(),
            rows,
        })
    }

    pub(crate) fn move_hunk(&self, forward: bool, documents: &mut Documents) -> Result<()> {
        let DocumentPane { buffer_id, view_id } = self.pane;
        let document = documents
            .text(buffer_id)
            .context("document has not loaded")?;
        ensure!(
            self.compared_version == Some(document.version()),
            "wait for the Git comparison to finish"
        );
        let cursor = documents.position(buffer_id, view_id).unwrap_or_default().0;
        let last = document.line_count().saturating_sub(1);
        let candidates = self
            .changes
            .iter()
            .map(|change| change.modified_rows(last).start);
        let line = if forward {
            candidates.filter(|&line| line > cursor).min()
        } else {
            candidates.filter(|&line| line < cursor).max()
        };
        if let Some(line) = line {
            documents.edit(buffer_id, view_id, |text| {
                text.goto_line(view_id, line);
                Ok(TextEffect::default())
            })?;
        }
        Ok(())
    }

    pub(crate) fn line_mark(
        &self,
        version: Option<u64>,
        lines: usize,
        line: usize,
    ) -> Option<(char, &'static str)> {
        if version != self.compared_version {
            return None;
        }
        let last = lines.saturating_sub(1);
        let i = self
            .changes
            .partition_point(|change| change.modified_rows(last).end <= line);
        let change = self.changes.get(i)?;
        if !change.modified_rows(last).contains(&line) {
            return None;
        }
        if change.modified.is_empty() {
            Some(('-', "git.deleted"))
        } else {
            Some(('+', "git.added"))
        }
    }

    pub(crate) fn render(
        &mut self,
        frame: &mut Frame,
        area: PreviewArea,
        focused: bool,
        documents: &mut Documents,
        loading: &str,
    ) {
        self.worktree.area = None;
        self.index_area = None;
        if area.width == 0 || area.height == 0 {
            return;
        }
        let mut body = area;
        if self.target.is_some() && area.height >= 3 {
            body.height -= 1;
        }
        let (index_area, worktree_area) =
            if body.width >= 24 && matches!(self.layout, Layout::Automatic) {
                body.split_preview()
            } else if self.target.is_some() && body.height >= 4 {
                let height = body.height / 2;
                (
                    PreviewArea { height, ..body },
                    PreviewArea {
                        y: body.y + height,
                        height: body.height - height,
                        ..body
                    },
                )
            } else {
                (PreviewArea { width: 0, ..body }, body)
            };
        let DocumentPane { buffer_id, view_id } = self.pane;
        let cursor_shape =
            CursorShape::for_mode(documents.mode(buffer_id, view_id).unwrap_or("normal"));
        let modified = documents.modified(buffer_id).unwrap_or(false);
        let version = documents.text(buffer_id).map(TextBuffer::version);
        let lines = documents.line_count(buffer_id).unwrap_or(1);
        let gutter = gutter_width(lines, worktree_area.width);
        let height = worktree_area.height - 1;
        let (before, after) = match (self.target.is_some(), &self.source, modified) {
            (_, Source::Staged { .. }, _) => ("Last Commit", "Staged"),
            (true, Source::Worktree(_), true) => ("Staged", "Current Edit [+]"),
            (true, Source::Worktree(_), false) => ("Staged", "Current Edit"),
            (false, Source::Worktree(_), true) => ("Index", "Working Tree [+]"),
            (false, Source::Worktree(_), false) => ("Index", "Working Tree"),
        };
        let mut rows = vec![header(after, worktree_area.width)];
        let mut scroll = 0;
        if let Some(render) = documents.render(
            buffer_id,
            view_id,
            worktree_area.width - gutter,
            height,
            focused,
        ) {
            scroll = render.scroll;
            for (offset, mut row) in render.rows.into_iter().enumerate() {
                let line = scroll + offset;
                number_line(&mut row, line, gutter, self.line_mark(version, lines, line));
                rows.push(row);
            }
            self.worktree.area = Some(worktree_area);
            self.worktree.gutter = gutter;
            self.worktree.positions = render.hit_positions;
            if focused {
                frame.cursor = render.cursor.and_then(|(x, y)| {
                    Some((
                        u16::try_from(worktree_area.x + gutter + usize::from(x)).ok()?,
                        u16::try_from(worktree_area.y + 1 + usize::from(y)).ok()?,
                    ))
                });
                frame.cursor_shape = cursor_shape;
                if let Some(text) = documents.text(buffer_id) {
                    frame.prompt = text.pending_input(view_id);
                }
            }
        } else if height > 0 && !loading.is_empty() {
            rows.push(header(loading, worktree_area.width));
        }
        if index_area.width > 0 {
            self.index_area = Some(index_area);
            let changes = if version == self.compared_version {
                &self.changes[..]
            } else {
                &[]
            };
            let gutter = gutter_width(self.index.line_count(), index_area.width);
            self.viewport.scroll = original_line(changes, scroll);
            let mut index_rows = vec![header(before, index_area.width)];
            let rendered = self.index.render_preview(
                &mut self.viewport,
                index_area.width - gutter,
                index_area.height - 1,
                false,
            );
            for (offset, mut row) in rendered.into_iter().enumerate() {
                let line = self.viewport.scroll + offset;
                let i = changes.partition_point(|change| change.original.end <= line);
                let mark = changes
                    .get(i)
                    .filter(|change| change.original.contains(&line))
                    .map(|_| ('-', "git.deleted"));
                number_line(&mut row, line, gutter, mark);
                index_rows.push(row);
            }
            put_rows(frame, index_area, index_rows);
        }
        put_rows(frame, worktree_area, rows);
        if body.height < area.height
            && let Some(target) = &self.target
        {
            let mode = documents.mode(buffer_id, view_id).unwrap_or("normal");
            let (row, column) = documents.position(buffer_id, view_id).unwrap_or_default();
            let status = format!("{mode}  {}  {}:{}", target.path, row + 1, column + 1);
            let status_area = PreviewArea {
                y: area.y + body.height,
                height: 1,
                ..area
            };
            put_rows(frame, status_area, vec![header(&status, area.width)]);
        }
    }

    pub(crate) fn index_hit(&self, event: &MouseEvent) -> bool {
        self.index_area
            .is_some_and(|area| area.contains(usize::from(event.column), usize::from(event.row)))
    }

    pub(crate) fn mouse(
        &mut self,
        event: &MouseEvent,
        scroll_lines: usize,
        documents: &mut Documents,
    ) -> Result<bool> {
        let baseline_scroll = self.target.is_some() && self.index_hit(event);
        let hit = &mut self.worktree;
        if event.kind == MouseKind::Release {
            return Ok(std::mem::take(&mut hit.dragging));
        }
        let (x, y) = (event.column.into(), event.row.into());
        let extend = event.kind == MouseKind::Drag;
        let scrolling = matches!(event.kind, MouseKind::ScrollUp | MouseKind::ScrollDown);
        let area = hit.area.filter(|area| area.contains(x, y));
        if area.is_none() && !(scrolling && baseline_scroll && hit.area.is_some()) {
            return Ok(extend && hit.dragging);
        }
        let DocumentPane { buffer_id, view_id } = self.pane;
        if scrolling {
            hit.dragging = false;
            let lines = scroll_lines.min(isize::MAX as usize) as isize;
            let delta = if event.kind == MouseKind::ScrollUp {
                -lines
            } else {
                lines
            };
            documents.edit(buffer_id, view_id, |text| {
                text.scroll_view(view_id, 0, delta);
                Ok(TextEffect::default())
            })?;
        } else if let Some(area) = area
            && (!extend || hit.dragging)
            && !documents.is_reloading(buffer_id)
        {
            let position = y
                .checked_sub(area.y + 1)
                .and_then(|line| hit.positions.get(line))
                .and_then(|row| row.get(x.saturating_sub(area.x + hit.gutter)));
            if let Some(&position) = position {
                documents.edit(buffer_id, view_id, |text| {
                    text.select_at(view_id, position, extend);
                    Ok(TextEffect::default())
                })?;
                hit.dragging = true;
            }
        }
        Ok(true)
    }
}
