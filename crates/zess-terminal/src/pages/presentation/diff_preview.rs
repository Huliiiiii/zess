use std::collections::HashMap;
use std::rc::Rc;

use serde_json::Value;
use zess_git::{DiffSide, DiffSource, patch::LineKind};
use zess_plugin::{DiffEdge, DiffSelectionCommand, PreviewArea, PreviewContent, StatusContent};
use zess_protocol::editor_events::{DiffSelection, EditorSelection};
use zess_text::diff::{Diff, Presentation, Selection};
use zess_text::{PreviewViewport, RenderResult, TextBuffer, TextPromptKind};
use zess_ui::{FrameRow, HalfPageScroll, SELECTION_MATCH_STYLE, ScrollDirection, TextStyle};

use super::{PREVIEW_VIEW, span};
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

pub(super) struct DiffText {
    pub(super) buffer: TextBuffer,
    raw_rows: Vec<usize>,
    patch_selection: Option<(Vec<zess_text::Cursor>, zess_text::TextMode)>,
}

impl DiffText {
    fn split(&self) -> anyhow::Result<Self> {
        let mut buffer = TextBuffer::new(&self.buffer.text());
        buffer.set_readonly(true);
        let state = self.buffer.view(PREVIEW_VIEW).workspace_state();
        buffer.restore_view(
            PREVIEW_VIEW,
            &state.ranges,
            state.primary,
            &state.mode,
            state.scroll,
            state.horizontal_scroll,
        )?;
        Ok(Self {
            buffer,
            raw_rows: self.raw_rows.clone(),
            patch_selection: self.patch_selection.clone(),
        })
    }

    fn new(diff: &Diff, raw_row: Option<usize>) -> Option<Self> {
        let mut source = String::new();
        let mut raw_rows = Vec::new();
        for raw in 0..diff.index.rows.len() {
            let Some(line) = diff.source_text(raw) else {
                continue;
            };
            if !raw_rows.is_empty() && !source.ends_with('\n') {
                source.push('\n');
            }
            source.push_str(line);
            raw_rows.push(raw);
        }
        if raw_rows.is_empty() {
            return None;
        }
        let mut text = Self {
            buffer: TextBuffer::new(&source),
            raw_rows,
            patch_selection: None,
        };
        text.buffer.set_readonly(true);
        text.goto_raw(raw_row);
        Some(text)
    }

    fn goto_raw(&mut self, raw_row: Option<usize>) {
        let line = raw_row
            .and_then(|raw| self.raw_rows.binary_search(&raw).ok())
            .unwrap_or(0);
        self.buffer.goto_line(PREVIEW_VIEW, line);
        self.mark_patch_selection();
    }

    fn mark_patch_selection(&mut self) {
        self.patch_selection = Some((
            self.buffer.selections(PREVIEW_VIEW),
            self.buffer.view(PREVIEW_VIEW).text_mode(),
        ));
    }

    pub(super) fn patch_selected(&self) -> bool {
        self.patch_selection
            .as_ref()
            .is_some_and(|(cursors, mode)| {
                self.buffer.view(PREVIEW_VIEW).text_mode() == *mode
                    && self.buffer.selections(PREVIEW_VIEW) == *cursors
            })
    }

    pub(super) fn retain_patch_selection(&mut self) {
        if !self.patch_selected() {
            self.patch_selection = None;
        }
    }

    pub(super) fn raw_row(&self, line: usize) -> Option<usize> {
        self.raw_rows.get(line).copied()
    }

    pub(super) fn cursor_raw_row(&self) -> Option<usize> {
        self.raw_row(self.buffer.view(PREVIEW_VIEW).cursor().0)
    }

    pub(super) fn patch_selection_for(
        &self,
        diff: &Diff,
        cursor: &zess_text::Cursor,
    ) -> Option<Selection> {
        let mut selection = Selection::Line { head: None };
        let head = self.raw_row(cursor.row)?;
        let anchor = self.raw_row(cursor.anchor_row)?;
        selection.select_at(&diff.index, anchor, false);
        if anchor != head {
            selection.select_at(&diff.index, head, true);
        }
        Some(selection)
    }
}

pub(super) struct DiffPreview {
    pub(super) diff: Rc<Diff>,
    pub(super) presentation: Presentation,
    pub(super) selection: Selection,
    pub(super) follow_selection: bool,
    show_search_match: bool,
    search: Option<Search>,
    pub(super) text: Option<DiffText>,
}

impl DiffPreview {
    pub(super) fn new(diff: Diff) -> Self {
        let presentation = if diff.rendered.is_some() {
            Presentation::Rendered
        } else {
            Presentation::Raw
        };
        let selection = diff.index(presentation).initial_selection();
        let text = if presentation == Presentation::Raw && diff.source.is_some() {
            DiffText::new(&diff, selection.row())
        } else {
            None
        };
        Self {
            diff: Rc::new(diff),
            presentation,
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
            presentation: self.presentation,
            selection: self.selection.clone(),
            follow_selection: self.follow_selection,
            show_search_match: false,
            search: None,
            text: self.text.as_ref().map(DiffText::split).transpose()?,
        })
    }

    pub(super) fn initial_scroll(&self) -> usize {
        if self.presentation == Presentation::Raw && self.text.is_none() {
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
        let index = self.diff.index(self.presentation);
        let forward = side == zess_git::DiffSide::Unstaged;
        let edge = if let Some(text) = &self.text
            && !text.patch_selected()
        {
            let rows = text
                .buffer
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
            text.buffer
                .set_text_mode(PREVIEW_VIEW, zess_text::TextMode::Normal)
                .expect("read-only previews support normal mode");
            text.goto_raw(self.selection.row());
        }
    }

    pub(super) fn restore_from(&mut self, previous: &Self, viewport: &PreviewViewport) {
        self.presentation =
            if previous.presentation == Presentation::Rendered && self.diff.rendered.is_none() {
                Presentation::Raw
            } else {
                previous.presentation
            };
        self.selection = previous.patch_selection_at_cursor();
        self.selection.reconcile(
            &previous.diff,
            &self.diff,
            previous.presentation,
            self.presentation,
        );
        self.follow_selection = previous.follow_selection;
        if self.presentation == Presentation::Rendered {
            self.text = None;
        } else if let Some(text) = &mut self.text {
            text.goto_raw(self.selection.row());
        } else if previous.text.is_some() {
            self.text = DiffText::new(&self.diff, self.selection.row());
        }
        if !self.follow_selection
            && let Some(text) = &mut self.text
        {
            text.buffer.scroll_view(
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
                cursors: text.buffer.selections(PREVIEW_VIEW),
            };
        }
        let rows = self.selection.rows(self.diff.index(self.presentation));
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
                .and_then(|i| self.diff.index(self.presentation).rows.get(i))
        };
        let mode = if let Some(text) = &self.text
            && !text.patch_selected()
        {
            text.buffer.view(PREVIEW_VIEW).mode()
        } else if self.presentation == Presentation::Rendered && !self.diff.mapped_rendering() {
            "browse"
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

    pub(super) const fn cancel_search(&mut self, viewport: &mut PreviewViewport) {
        if let Some(search) = self.search.take() {
            self.selection = search.selection;
            self.follow_selection = search.follow_selection;
            self.show_search_match = search.show_search_match;
            viewport.scroll = search.scroll;
            viewport.horizontal_scroll = search.horizontal_scroll;
        }
    }

    pub(super) fn toggle_text(&mut self, viewport: &mut PreviewViewport) -> bool {
        if self.diff.rendered.is_none() {
            return false;
        }
        self.cancel_search(viewport);
        if self.text.is_some() {
            self.selection = self.patch_selection_at_cursor();
            self.text = None;
            let raw = self.selection.row().unwrap_or(0);
            self.selection.reconcile(
                &self.diff,
                &self.diff,
                Presentation::Raw,
                Presentation::Rendered,
            );
            viewport.scroll = self.diff.rendered_row_at_raw(raw);
            self.presentation = Presentation::Rendered;
        } else {
            let raw = match self.presentation {
                Presentation::Raw => self.selection.row(),
                Presentation::Rendered if self.diff.mapped_rendering() => {
                    let row = self.selection.row().unwrap_or(viewport.scroll);
                    self.diff
                        .raw_row(Presentation::Rendered, row)
                        .or_else(|| self.diff.raw_selection_at_rendered(row).row())
                }
                Presentation::Rendered if self.follow_selection => self.selection.row(),
                Presentation::Rendered => {
                    self.diff.raw_selection_at_rendered(viewport.scroll).row()
                }
            };
            let Some(text) = DiffText::new(&self.diff, raw) else {
                return true;
            };
            if self.presentation == Presentation::Rendered {
                self.selection.reconcile(
                    &self.diff,
                    &self.diff,
                    Presentation::Rendered,
                    Presentation::Raw,
                );
            }
            self.text = Some(text);
            self.presentation = Presentation::Raw;
        }
        viewport.horizontal_scroll = 0;
        self.follow_selection = true;
        self.show_search_match = false;
        true
    }

    pub(super) fn activate(&mut self, viewport: &mut PreviewViewport) {
        if let Some(text) = &mut self.text {
            if !self.follow_selection && text.patch_selected() {
                let first_visible = viewport.scroll.min(text.raw_rows.len() - 1);
                let last_visible = viewport
                    .scroll
                    .saturating_add(viewport.height.saturating_sub(1))
                    .min(text.raw_rows.len() - 1);
                self.selection.focus_visible(
                    &self.diff.index,
                    text.raw_rows[first_visible]..text.raw_rows[last_visible] + 1,
                );
                text.goto_raw(self.selection.row());
            }
            self.follow_selection = true;
            return;
        }
        if self.presentation == Presentation::Rendered && !self.diff.mapped_rendering() {
            if !self.follow_selection {
                self.selection = self.diff.raw_selection_at_rendered(viewport.scroll);
            }
            self.presentation = Presentation::Raw;
            viewport.scroll = self.selection.row().unwrap_or(0);
            viewport.horizontal_scroll = 0;
        } else if !self.follow_selection {
            self.selection.focus_visible(
                self.diff.index(self.presentation),
                viewport.scroll..viewport.scroll.saturating_add(viewport.height.max(1)),
            );
        }
        self.follow_selection = true;
    }

    pub(super) fn deactivate(&mut self, viewport: &mut PreviewViewport) {
        self.show_search_match = false;
        if self.text.is_none()
            && self.presentation == Presentation::Raw
            && self.diff.rendered.is_some()
        {
            viewport.scroll = self.diff.rendered_row_at_raw(viewport.scroll);
            self.presentation = Presentation::Rendered;
            viewport.horizontal_scroll = 0;
        }
    }

    pub(super) fn selection_command(
        &mut self,
        command: DiffSelectionCommand,
        count: usize,
        height: usize,
    ) {
        let index = self.diff.index(self.presentation);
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

    pub(super) fn hit_row(&self, row: Option<usize>) -> (Option<usize>, bool) {
        if let Some(text) = &self.text {
            (row.and_then(|row| text.raw_row(row)), false)
        } else if self.presentation == Presentation::Rendered && !self.diff.mapped_rendering() {
            (
                row.and_then(|row| self.diff.raw_selection_at_rendered(row).row()),
                true,
            )
        } else {
            (row, false)
        }
    }

    pub(super) fn select_at(
        &mut self,
        row: Option<usize>,
        position: Option<usize>,
        extend: bool,
        switches_to_raw: bool,
    ) -> bool {
        let selected = row.is_some_and(|row| {
            let index = self.diff.index(self.presentation);
            if !extend && self.text.is_some() && index.rows[row].kind == Some(LineKind::Context) {
                self.selection = Selection::Line { head: None };
            }
            self.selection.select_at(index, row, extend)
        });
        if selected {
            self.follow_selection = extend || switches_to_raw;
            self.show_search_match = false;
            if let Some(text) = &mut self.text {
                if let Some(position) = position {
                    text.buffer.select_at(PREVIEW_VIEW, position, extend);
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

    pub(super) fn render_text(
        &mut self,
        area: PreviewArea,
        viewport: &mut PreviewViewport,
        focused: bool,
        options: Option<&Value>,
    ) -> Option<(PreviewArea, RenderResult)> {
        let text = self.text.as_mut()?;
        let layout = DiffRowLayout::new(area.width, options, Some(self.diff.line_number_width))
            .with_change_gutter();
        let body = PreviewArea {
            x: area.x + layout.body_start(),
            y: area.y,
            width: layout.body_width(),
            height: area.height,
        };
        let mut render = text
            .buffer
            .render(PREVIEW_VIEW, body.width, body.height, focused);
        viewport.horizontal_scroll = text.buffer.view(PREVIEW_VIEW).horizontal_scroll();
        let patch_selected = text.patch_selected();
        for (i, row) in render.rows.iter_mut().enumerate() {
            let Some(raw) = text.raw_row(render.scroll + i) else {
                continue;
            };
            let metadata = &self.diff.index.rows[raw];
            *row = layout.render(
                std::mem::take(&mut row.spans),
                "",
                metadata.new_line.or(metadata.old_line),
                Self::line_style(&self.diff, metadata.kind),
                0,
                focused && patch_selected && self.selection.contains(&self.diff.index, raw),
            );
        }
        Some((body, render))
    }

    pub(super) fn render(
        &self,
        viewport: &mut PreviewViewport,
        focused: bool,
        interactive: bool,
        options: Option<&Value>,
        styles: &mut HashMap<String, TextStyle>,
    ) -> Vec<FrameRow> {
        let width = viewport.width;
        let height = viewport.height;
        let index = self.diff.index(self.presentation);
        let search_match = if focused && self.show_search_match {
            self.selection.row()
        } else {
            None
        };
        if self.follow_selection
            && (self.presentation == Presentation::Raw || self.diff.mapped_rendering())
            && let Some(range) = self.selection.rows(index)
        {
            viewport.scroll = viewport.scroll.min(*range.start());
            if let Some(head) = self.selection.row() {
                viewport.scroll = viewport
                    .scroll
                    .max(head.saturating_add(1).saturating_sub(height.max(1)));
            }
        }
        viewport.scroll = viewport.scroll.min(
            self.diff
                .display_rows(self.presentation)
                .saturating_sub(height.max(1)),
        );
        let line_numbers = interactive && self.presentation == Presentation::Raw;
        let layout = DiffRowLayout::new(
            width,
            options,
            line_numbers.then_some(self.diff.line_number_width),
        );
        viewport.horizontal_scroll = viewport.horizontal_scroll.min(
            self.diff
                .display_width(self.presentation)
                .saturating_sub(layout.body_width()),
        );
        let range = viewport.scroll
            ..viewport
                .scroll
                .saturating_add(height)
                .min(self.diff.display_rows(self.presentation));
        if self.presentation == Presentation::Rendered
            && let Some(rendered) = &self.diff.rendered
        {
            styles.extend(rendered.styles.clone());
            return range
                .map(|index_row| {
                    let mut spans = rendered.rows[index_row].spans.clone();
                    let matched = search_match == Some(index_row);
                    if matched {
                        for span in &mut spans {
                            span.base_style = Some(std::mem::take(&mut span.style));
                            span.style = SELECTION_MATCH_STYLE.into();
                        }
                    }
                    layout.render(
                        spans,
                        if matched { SELECTION_MATCH_STYLE } else { "" },
                        None,
                        None,
                        viewport.horizontal_scroll,
                        focused
                            && self.diff.mapped_rendering()
                            && self.selection.contains(index, index_row),
                    )
                })
                .collect();
        }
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
                let change = if search_match != Some(i)
                    && matches!(self.diff.source, Some(DiffSource::Changes { .. }))
                {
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
        viewport.scroll = search.scroll;
        viewport.horizontal_scroll = search.horizontal_scroll;
        self.follow_selection = search.follow_selection;
        self.show_search_match = false;
        if pattern.is_empty() {
            return Ok(false);
        }
        let found = self.diff.search(
            self.presentation,
            pattern,
            self.selection.row(),
            search.forward,
        )?;
        if let Some(found) = found {
            self.selection.set_head(Some(found));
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
        let found = self
            .diff
            .search(self.presentation, pattern, self.selection.row(), forward)?;
        if let Some(found) = found {
            self.selection.set_head(Some(found));
            self.follow_selection = true;
            self.show_search_match = true;
        }
        Ok(found.is_some())
    }
}
