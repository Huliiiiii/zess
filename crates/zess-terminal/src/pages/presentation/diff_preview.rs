use std::rc::Rc;

use serde_json::Value;
use zess_git::{DiffSide, DiffSource, patch::LineKind};
use zess_plugin::{DiffEdge, DiffSelectionCommand, PreviewArea, PreviewContent, StatusContent};
use zess_protocol::editor_events::{DiffSelection, EditorSelection};
use zess_text::diff::{Diff, Selection};
use zess_text::{PreviewViewport, RenderResult, TextPromptKind};
use zess_ui::{FrameRow, HalfPageScroll, SELECTION_MATCH_STYLE, ScrollDirection};

use super::{
    PREVIEW_VIEW,
    patch::{DiffText, Highlight, PatchHit},
    span,
};
use crate::presentation::{ChangedLine, ChangedLineStyle, DiffRowLayout, HunkMarker};

struct Search {
    forward: bool,
    selection: Selection,
    scroll: usize,
    horizontal_scroll: usize,
    follow_selection: bool,
    show_search_match: bool,
}

impl Search {
    const fn kind(&self) -> TextPromptKind {
        if self.forward {
            TextPromptKind::SearchForward
        } else {
            TextPromptKind::SearchBackward
        }
    }
}

pub(super) struct DiffPreview {
    pub(super) diff: Rc<Diff>,
    pub(super) selection: Selection,
    pub(super) follow_selection: bool,
    show_search_match: bool,
    search: Option<Search>,
    pub(super) text: Option<Box<DiffText>>,
}

impl DiffPreview {
    pub(super) fn new(diff: Diff) -> Self {
        let selection = diff.index.initial_selection();
        let text = if diff.source.is_some() {
            DiffText::new(&diff, selection.row())
        } else {
            None
        };
        Self {
            diff: Rc::new(diff),
            selection,
            follow_selection: true,
            show_search_match: false,
            search: None,
            text,
        }
    }

    pub(super) fn matches(&self, content: &PreviewContent) -> bool {
        match content {
            PreviewContent::Diff { text } => self.diff.source.is_none() && self.diff.raw == *text,
            PreviewContent::GitDiff { diff } => self.diff.matches_git(diff),
            _ => false,
        }
    }

    pub(super) fn split(&self) -> anyhow::Result<Self> {
        Ok(Self {
            diff: self.diff.clone(),
            selection: self.selection.clone(),
            follow_selection: self.follow_selection,
            show_search_match: false,
            search: None,
            text: self
                .text
                .as_ref()
                .map(|text| text.split(&self.diff))
                .transpose()?,
        })
    }

    pub(super) fn initial_scroll(&self) -> usize {
        if self.text.is_none() {
            self.diff
                .index
                .rows
                .iter()
                .position(|row| row.hunk.is_some())
                .unwrap_or(0)
        } else {
            0
        }
    }

    pub(super) fn patch_selection_at_cursor(&self) -> Selection {
        if let Some(text) = &self.text
            && !text.patch_selected()
        {
            let mut selection = Selection::Line { head: None };
            if let Some(row) = text.cursor_raw_row() {
                selection.select_at(&self.diff.index, row, false);
            }
            return selection;
        }
        self.selection.clone()
    }

    pub(super) fn advance_patch_selection(&mut self, side: zess_git::DiffSide) {
        let index = &self.diff.index;
        let forward = side == zess_git::DiffSide::Unstaged;
        let edge = if let Some(text) = &self.text
            && !text.patch_selected()
        {
            let rows = text
                .buffer()
                .selections(PREVIEW_VIEW)
                .into_iter()
                .flat_map(|cursor| [cursor.row, cursor.anchor_row])
                .filter_map(|row| text.raw_row(row));
            if forward { rows.max() } else { rows.min() }
        } else {
            self.selection.rows(index).map(|range| {
                if forward {
                    *range.end()
                } else {
                    *range.start()
                }
            })
        };
        let Some(edge) = edge else {
            return;
        };
        let mut selection = Selection::Line { head: None };
        if !selection.select_at(index, edge, false) {
            return;
        }
        selection.move_by(index, forward, true);
        if selection.row() == Some(edge) {
            return;
        }
        selection.select_block(index);
        self.selection = selection;
        self.follow_selection = true;
        self.show_search_match = false;
        if let Some(text) = &mut self.text {
            text.buffer_mut()
                .set_text_mode(PREVIEW_VIEW, zess_text::TextMode::Normal)
                .expect("read-only previews support normal mode");
            text.goto_raw(self.selection.row());
        }
    }

    pub(super) fn restore_from(&mut self, previous: &Self, viewport: &PreviewViewport) {
        self.selection = previous.patch_selection_at_cursor();
        self.selection.reconcile(&previous.diff, &self.diff);
        self.follow_selection = previous.follow_selection;
        if let Some(text) = &mut self.text {
            if let Some(old) = &previous.text {
                text.side = old.side;
                text.layout = old.layout;
                let explicit =
                    crate::pages::live_diff::has_explicit_selection(old.buffer(), PREVIEW_VIEW);
                if (old.patch_selected() && !explicit)
                    || !text.restore_selection(old, &previous.diff, &self.diff)
                {
                    if explicit {
                        self.selection = Selection::Line { head: None };
                    }
                    text.goto_raw(self.selection.row());
                }
            } else {
                text.goto_raw(self.selection.row());
            }
        }
        if !self.follow_selection
            && let Some(text) = &mut self.text
        {
            text.buffer_mut().scroll_view(
                PREVIEW_VIEW,
                isize::try_from(viewport.horizontal_scroll).unwrap_or(isize::MAX),
                isize::try_from(viewport.scroll).unwrap_or(isize::MAX),
            );
        }
    }

    pub(super) fn event_selection(&self) -> EditorSelection {
        if let Some(text) = &self.text
            && !text.patch_selected()
        {
            return EditorSelection::Text {
                cursors: text.buffer().selections(PREVIEW_VIEW),
            };
        }
        let rows = self.selection.rows(&self.diff.index);
        EditorSelection::Diff {
            diff_selection: DiffSelection {
                row: self.selection.row(),
                start_row: rows.as_ref().map(|range| *range.start()),
                end_row: rows.as_ref().map(|range| *range.end()),
            },
        }
    }

    pub(super) fn status(&self) -> (&str, StatusContent) {
        let metadata = if let Some(text) = &self.text {
            text.cursor_raw_row().map(|raw| &self.diff.index.rows[raw])
        } else {
            self.selection
                .row()
                .and_then(|i| self.diff.index.rows.get(i))
        };
        let mode = if let Some(text) = &self.text
            && !text.patch_selected()
        {
            text.buffer().view(PREVIEW_VIEW).mode()
        } else {
            match &self.selection {
                Selection::Block { .. } => "hunk",
                Selection::Line { .. } => "line",
                Selection::Range { .. } => "range",
            }
        };
        (
            mode,
            StatusContent::Diff {
                old_line: metadata.and_then(|row| row.old_line),
                new_line: metadata.and_then(|row| row.new_line),
                selection_count: usize::from(metadata.is_some()),
            },
        )
    }

    pub(super) fn cancel_search(&mut self, viewport: &mut PreviewViewport) {
        if let Some(search) = self.search.take() {
            self.selection = search.selection;
            self.follow_selection = search.follow_selection;
            self.show_search_match = search.show_search_match;
            if let Some(text) = &mut self.text {
                text.goto_raw(self.selection.row());
            }
            viewport.scroll = search.scroll;
            viewport.horizontal_scroll = search.horizontal_scroll;
        }
    }

    pub(super) fn activate(&mut self, viewport: &PreviewViewport) {
        if let Some(text) = &mut self.text {
            if !self.follow_selection
                && text.patch_selected()
                && let Some(row) = text.visible_target(
                    &self.diff,
                    viewport.scroll..viewport.scroll.saturating_add(viewport.height),
                )
            {
                self.selection.focus_visible(&self.diff.index, row..row + 1);
                text.goto_raw(Some(row));
            }
            self.follow_selection = true;
            return;
        }
        if !self.follow_selection {
            self.selection.focus_visible(
                &self.diff.index,
                viewport.scroll..viewport.scroll.saturating_add(viewport.height.max(1)),
            );
        }
        self.follow_selection = true;
    }

    pub(super) const fn deactivate(&mut self) {
        self.show_search_match = false;
    }

    pub(super) fn selection_command(
        &mut self,
        command: DiffSelectionCommand,
        count: usize,
        height: usize,
    ) {
        let index = &self.diff.index;
        let mut selection = self.patch_selection_at_cursor();
        match command {
            DiffSelectionCommand::MoveHunk(motion) => {
                selection.move_hunk(index, motion, count);
            }
            DiffSelectionCommand::Move(direction) => {
                for _ in 0..count.max(1) {
                    selection.move_by(index, matches!(direction, ScrollDirection::Down), false);
                }
            }
            DiffSelectionCommand::GotoEdge(edge) => {
                selection.move_to_edge(
                    index,
                    matches!(edge, DiffEdge::Last),
                    (count > 1).then_some(count),
                );
            }
            DiffSelectionCommand::HalfPage(direction) => {
                let page = HalfPageScroll::new(height, count.max(1), direction);
                let head = selection.row().unwrap_or(0);
                selection.move_to(index, page.target_row(head));
            }
            DiffSelectionCommand::SelectHunk => selection.select_block(index),
            DiffSelectionCommand::ToggleMode => selection.toggle(index),
            DiffSelectionCommand::ToggleRange => selection.toggle_range(),
            DiffSelectionCommand::CancelRange => {
                if !selection.cancel_range() {
                    return;
                }
            }
        }
        self.selection = selection;
        self.follow_selection = true;
        self.show_search_match = false;
        if let Some(text) = &mut self.text {
            text.goto_raw(self.selection.row());
        }
    }

    pub(super) fn hit_row(
        &self,
        area: PreviewArea,
        x: usize,
        row: Option<usize>,
    ) -> Option<PatchHit> {
        let raw = row?;
        match &self.text {
            Some(text) => text.hit(area, x, raw),
            None => Some(PatchHit { raw, side: None }),
        }
    }

    pub(super) fn select_at(
        &mut self,
        hit: Option<PatchHit>,
        position: Option<usize>,
        extend: bool,
    ) -> bool {
        let Some(hit) = hit else { return false };
        if let Some(text) = &mut self.text
            && !text.focus_hit(hit, extend)
        {
            return false;
        }
        let row = hit.raw;
        let selected = {
            let index = &self.diff.index;
            if !extend
                && self.text.is_some()
                && index
                    .rows
                    .get(row)
                    .is_some_and(|r| r.kind == Some(LineKind::Context))
            {
                self.selection = Selection::Line { head: None };
            }
            self.selection.select_at(index, row, extend)
        };
        if selected {
            self.follow_selection = extend;
            self.show_search_match = false;
            if let Some(text) = &mut self.text {
                if let Some(position) = position {
                    text.buffer_mut().select_at(PREVIEW_VIEW, position, extend);
                    text.mark_patch_selection();
                } else {
                    text.goto_raw(self.selection.row());
                }
            }
        }
        selected
    }

    fn line_style(diff: &Diff, kind: Option<LineKind>) -> Option<ChangedLineStyle> {
        let change = match kind {
            Some(LineKind::Addition) => ChangedLine::Added,
            Some(LineKind::Deletion) => ChangedLine::Deleted,
            _ => return None,
        };
        let staged = matches!(
            diff.source,
            Some(DiffSource::Changes {
                side: DiffSide::Staged
            })
        );
        Some(change.with_marker(staged.then_some(HunkMarker::Staged)))
    }

    pub(super) fn set_layout(
        &mut self,
        layout: super::Layout,
        area: PreviewArea,
        options: Option<&Value>,
    ) {
        if let Some(text) = &mut self.text {
            let (left, right) = area.split_preview();
            let available = |column: PreviewArea| {
                DiffRowLayout::new(column.width, options, Some(self.diff.line_number_width))
                    .with_change_gutter()
                    .body_width()
            };
            text.layout = layout.at_width(available(left) + available(right));
        }
    }

    pub(super) fn render_text(
        &mut self,
        area: PreviewArea,
        viewport: &mut PreviewViewport,
        focused: bool,
        options: Option<&Value>,
    ) -> Option<(PreviewArea, RenderResult)> {
        let text = self.text.as_mut()?;
        let render = text.render(
            &self.diff,
            viewport,
            focused,
            Highlight {
                selection: &self.selection,
                search_match: self.show_search_match,
            },
            self.follow_selection,
            options,
        );
        Some((area, render))
    }

    pub(super) fn render(
        &self,
        viewport: &mut PreviewViewport,
        focused: bool,
        interactive: bool,
        options: Option<&Value>,
    ) -> Vec<FrameRow> {
        let width = viewport.width;
        let height = viewport.height;
        let index = &self.diff.index;
        let search_match = if focused && self.show_search_match {
            self.selection.row()
        } else {
            None
        };
        if self.follow_selection
            && let Some(range) = self.selection.rows(index)
        {
            viewport.scroll = viewport.scroll.min(*range.start());
            if let Some(head) = self.selection.row() {
                viewport.scroll = viewport
                    .scroll
                    .max(head.saturating_add(1).saturating_sub(height.max(1)));
            }
        }
        viewport.scroll = viewport
            .scroll
            .min(index.rows.len().saturating_sub(height.max(1)));
        let layout = DiffRowLayout::new(
            width,
            options,
            interactive.then_some(self.diff.line_number_width),
        );
        viewport.horizontal_scroll = viewport
            .horizontal_scroll
            .min(self.diff.width.saturating_sub(layout.body_width()));
        let range = viewport.scroll..viewport.scroll.saturating_add(height).min(index.rows.len());
        range
            .map(|i| {
                let metadata = &self.diff.index.rows[i];
                let base = match metadata.kind {
                    Some(LineKind::Addition) => "git.added",
                    Some(LineKind::Deletion) => "git.deleted",
                    None if metadata.hunk.is_some() => "keyword",
                    _ => "",
                };
                let style = if search_match == Some(i) {
                    SELECTION_MATCH_STYLE
                } else {
                    base
                };
                let change = if search_match != Some(i) && self.diff.source.is_some() {
                    Self::line_style(&self.diff, metadata.kind)
                } else {
                    None
                };
                layout.render(
                    vec![span(self.diff.display_line(i), style)],
                    style,
                    metadata.new_line.or(metadata.old_line),
                    change,
                    viewport.horizontal_scroll,
                    focused && self.selection.contains(index, i),
                )
            })
            .collect()
    }

    pub(super) fn search_kind(&self) -> Option<TextPromptKind> {
        self.search.as_ref().map(Search::kind)
    }

    pub(super) fn begin_search(&mut self, viewport: &PreviewViewport, forward: bool) {
        self.search = Some(Search {
            forward,
            selection: self.selection.clone(),
            scroll: viewport.scroll,
            horizontal_scroll: viewport.horizontal_scroll,
            follow_selection: self.follow_selection,
            show_search_match: self.show_search_match,
        });
    }

    pub(super) fn search(
        &mut self,
        viewport: &mut PreviewViewport,
        pattern: &str,
    ) -> anyhow::Result<bool> {
        let Some(search) = &self.search else {
            return Ok(false);
        };
        self.selection.clone_from(&search.selection);
        if let Some(text) = &mut self.text {
            text.goto_raw(self.selection.row());
        }
        viewport.scroll = search.scroll;
        viewport.horizontal_scroll = search.horizontal_scroll;
        self.follow_selection = search.follow_selection;
        self.show_search_match = false;
        if pattern.is_empty() {
            return Ok(false);
        }
        let found = self
            .diff
            .search(pattern, self.selection.row(), search.forward)?;
        if let Some(found) = found {
            self.selection.set_head(Some(found));
            if let Some(text) = &mut self.text {
                text.goto_raw(self.selection.row());
            }
            self.follow_selection = true;
            self.show_search_match = true;
        }
        Ok(found.is_some())
    }

    pub(super) const fn accept_search(&mut self) {
        self.search = None;
    }

    pub(super) fn repeat_search(&mut self, pattern: &str, forward: bool) -> anyhow::Result<bool> {
        if pattern.is_empty() {
            return Ok(false);
        }
        let found = self.diff.search(pattern, self.selection.row(), forward)?;
        if let Some(found) = found {
            self.selection.set_head(Some(found));
            if let Some(text) = &mut self.text {
                text.goto_raw(self.selection.row());
            }
            self.follow_selection = true;
            self.show_search_match = true;
        }
        Ok(found.is_some())
    }
}
