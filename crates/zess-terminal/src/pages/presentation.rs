mod diff_commands;
pub(super) use diff_commands::PreviewSource;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use serde_json::Value;
use zess_git::{DiffSide, patch::LineKind};
use zess_plugin::{
    PreviewArea, PreviewContent, PreviewLayout, PreviewPane, StatusConfig, StatusContent,
    StatusContext,
};
use zess_protocol::workspace_view::pages::PreviewPosition;
use zess_text::diff::{Diff, Presentation, Selection};
use zess_text::{PreviewViewport, TextBuffer, TextCommand, TextEffect, TextPromptKind};
use zess_ui::{
    DisplayRow, Frame, FrameRow, RowColumns, RowStyle, SELECTION_MATCH_STYLE, ScrollDirection,
    Span, TextStyle, align_row, clip_spans, fit, skip_columns, spans_width,
};

use super::Page;
use crate::documents::Documents;
use crate::presentation::{ChangedLine, DiffRowLayout, gutter_width, header_style};
use crate::statusline::{LoadingScope, Statuslines, Target, loading_text};

const STALE_GIT_PREVIEW_GRACE: Duration = Duration::from_millis(200);

fn span(text: impl Into<String>, style: &str) -> Span {
    Span {
        text: text.into(),
        style: style.into(),
        base_style: None,
    }
}

fn row(text: impl Into<String>, style: &str) -> FrameRow {
    FrameRow {
        spans: vec![span(text, style)],
    }
}

pub(crate) fn item_rows(
    rows: &[DisplayRow],
    columns: &RowColumns,
    viewport: &PreviewViewport,
    selected: &[String],
    jump: Option<&zess_ui::ItemJump>,
) -> Vec<FrameRow> {
    rows.iter()
        .enumerate()
        .skip(viewport.scroll)
        .take(viewport.height)
        .map(|(index, row)| {
            let style = if selected.contains(&row.id) {
                RowStyle::selected(&row.style)
            } else {
                RowStyle::named(&row.style)
            };
            let mut spans = zess_ui::item_label(row, &style, jump);
            skip_columns(&mut spans, viewport.horizontal_scroll);
            FrameRow {
                spans: align_row(
                    spans,
                    &row.cells,
                    &style,
                    &columns.layout(index, viewport.width),
                ),
            }
        })
        .collect()
}

// Each preview owns one buffer, so its local text view has a stable identity.
const PREVIEW_VIEW: u64 = 1;

struct DiffText {
    buffer: TextBuffer,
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

    fn patch_selected(&self) -> bool {
        self.patch_selection
            .as_ref()
            .is_some_and(|(cursors, mode)| {
                self.buffer.view(PREVIEW_VIEW).text_mode() == *mode
                    && self.buffer.selections(PREVIEW_VIEW) == *cursors
            })
    }

    fn raw_row(&self, line: usize) -> Option<usize> {
        self.raw_rows.get(line).copied()
    }

    fn cursor_raw_row(&self) -> Option<usize> {
        self.raw_row(self.buffer.view(PREVIEW_VIEW).cursor().0)
    }

    fn patch_selection_for(&self, diff: &Diff, cursor: &zess_text::Cursor) -> Option<Selection> {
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

struct DiffPreview {
    diff: Rc<Diff>,
    presentation: Presentation,
    selection: Selection,
    follow_selection: bool,
    show_search_match: bool,
    search: Option<diff_commands::Search>,
    text: Option<DiffText>,
}

impl DiffPreview {
    fn new(diff: Diff) -> Self {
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

    fn patch_selection_at_cursor(&self) -> Selection {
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

    fn toggle_text(&mut self, viewport: &mut PreviewViewport) -> bool {
        if self.diff.rendered.is_none() {
            return self.text.is_some();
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

    fn activate(&mut self, viewport: &mut PreviewViewport) {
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

    fn deactivate(&mut self, viewport: &mut PreviewViewport) {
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

    fn command(&mut self, name: &str, count: usize, height: usize) -> bool {
        let index = self.diff.index(self.presentation);
        let mut selection = self.patch_selection_at_cursor();
        match name {
            name if let Some(motion) = zess_plugin::HunkMotion::parse(name) => {
                selection.move_hunk(index, motion, count);
            }
            "diff.move-next" | "diff.move-previous" => {
                for _ in 0..count.max(1) {
                    selection.move_by(index, name.ends_with("next"), false);
                }
            }
            "diff.goto-first" | "diff.goto-last" => {
                selection.move_to_edge(index, name.ends_with("last"), (count > 1).then_some(count));
            }
            "diff.page-half-down" | "diff.page-half-up" => {
                let forward = name.ends_with("down");
                let direction = if forward {
                    ScrollDirection::Down
                } else {
                    ScrollDirection::Up
                };
                let distance =
                    zess_ui::HalfPageScroll::new(height, count.max(1), direction).distance();
                let head = selection.row().unwrap_or(0);
                selection.move_to(
                    index,
                    if forward {
                        head.saturating_add(distance)
                    } else {
                        head.saturating_sub(distance)
                    },
                );
            }
            "diff.select-hunk" => selection.select_block(index),
            "diff.toggle-selection" => selection.toggle(index),
            "diff.range-selection" => selection.toggle_range(),
            "diff.cancel-range-selection" => {
                if !selection.cancel_range() {
                    return true;
                }
            }
            _ => return false,
        }
        self.selection = selection;
        self.follow_selection = true;
        self.show_search_match = false;
        if let Some(text) = &mut self.text {
            text.goto_raw(self.selection.row());
        }
        true
    }

    fn render(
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
                layout.render(
                    vec![span(self.diff.display_line(i), style)],
                    style,
                    metadata.new_line.or(metadata.old_line),
                    None,
                    viewport.horizontal_scroll,
                    focused && self.selection.contains(index, i),
                )
            })
            .collect()
    }
}

#[derive(Clone)]
struct Items {
    primary: usize,
    anchor: usize,
    selecting: bool,
}

impl Items {
    fn choose(&mut self, target: usize, rows: &[DisplayRow], viewport: &mut PreviewViewport) {
        self.primary = target.min(rows.len().saturating_sub(1));
        if !self.selecting {
            self.anchor = self.primary;
        }
        viewport.scroll =
            zess_ui::scroll_with_margin(viewport.scroll, self.primary, viewport.height, 5);
    }

    fn command(
        &mut self,
        name: &str,
        count: usize,
        rows: &[DisplayRow],
        viewport: &mut PreviewViewport,
    ) -> bool {
        let target = match name {
            "data.move-up" => self.primary.saturating_sub(count),
            "data.move-down" => self.primary.saturating_add(count),
            "data.goto-first" => count.saturating_sub(1),
            "data.goto-last" => rows.len().saturating_sub(1),
            "data.page-half-up" => self
                .primary
                .saturating_sub((viewport.height / 2).max(1).saturating_mul(count)),
            "data.page-half-down" => self
                .primary
                .saturating_add((viewport.height / 2).max(1).saturating_mul(count)),
            "data.select-mode" => {
                self.selecting = !self.selecting;
                self.anchor = self.primary;
                return true;
            }
            "data.keep-primary" | "data.escape" if self.selecting => {
                self.selecting = false;
                self.anchor = self.primary;
                return true;
            }
            "data.select-all" => {
                self.selecting = true;
                self.anchor = 0;
                rows.len().saturating_sub(1)
            }
            _ => return false,
        };
        self.choose(target, rows, viewport);
        true
    }
}

enum Content {
    Text {
        buffer: TextBuffer,
        snapshot: Option<zess_plugin::SnapshotId>,
    },
    Rows {
        rows: Vec<DisplayRow>,
        columns: RowColumns,
        scope: &'static str,
        items: Option<Items>,
    },
    Diff(DiffPreview),
}

impl Content {
    fn new(content: PreviewContent, path: &str, root: &Path) -> Self {
        match content {
            PreviewContent::Text { text } => Self::Text {
                buffer: TextBuffer::new_remote_preview(&text, Path::new(path)),
                snapshot: None,
            },
            PreviewContent::Snapshot { snapshot } => Self::Text {
                buffer: TextBuffer::new_remote_preview(
                    &snapshot.text,
                    Path::new(&snapshot.id.path),
                ),
                snapshot: Some(snapshot.id),
            },
            PreviewContent::Diff { text } => Self::Diff(DiffPreview::new(Diff::new(text))),
            PreviewContent::GitDiff { diff } => {
                Self::Diff(DiffPreview::new(Diff::from_git(diff, root)))
            }
            PreviewContent::Rows {
                rows,
                column_alignment,
            } => Self::Rows {
                columns: RowColumns::measure(&rows, column_alignment),
                rows,
                scope: "preview",
                items: None,
            },
            PreviewContent::Items {
                rows,
                column_alignment,
            } => Self::Rows {
                columns: RowColumns::measure(&rows, column_alignment),
                rows,
                scope: "preview",
                items: Some(Items {
                    primary: 0,
                    anchor: 0,
                    selecting: false,
                }),
            },
            PreviewContent::Directory {
                rows,
                column_alignment,
            } => Self::Rows {
                columns: RowColumns::measure(&rows, column_alignment),
                rows,
                scope: "directory",
                items: None,
            },
            PreviewContent::Unsupported { message } => Self::Rows {
                rows: vec![DisplayRow {
                    text: message,
                    ..Default::default()
                }],
                columns: RowColumns::default(),
                scope: "preview",
                items: None,
            },
        }
    }

    const fn scope(&self) -> &str {
        match self {
            Self::Text { .. } => "preview",
            Self::Rows { items: Some(_), .. } => "preview-items",
            Self::Rows { .. } => "preview-rows",
            Self::Diff(diff) if diff.text.is_some() => "diff-text",
            Self::Diff(_) => "diff",
        }
    }

    fn text_buffer(&mut self) -> Option<&mut TextBuffer> {
        match self {
            Self::Text { buffer, .. } => Some(buffer),
            Self::Diff(diff) => diff.text.as_mut().map(|text| &mut text.buffer),
            Self::Rows { .. } => None,
        }
    }

    const fn view_kind(&self) -> &'static str {
        match self {
            Self::Text { .. } => "preview",
            Self::Diff(_) => "diff",
            Self::Rows { scope, .. } => scope,
        }
    }
}

struct Pane {
    id: String,
    path: String,
    header: String,
    loading: bool,
    interactive: bool,
    key_scope: Option<String>,
    content: Content,
    viewport: PreviewViewport,
    area: Option<PreviewArea>,
    text_body: Option<PreviewArea>,
    cursor: Option<(u16, u16)>,
}

impl Pane {
    fn split(&self) -> anyhow::Result<Self> {
        let content = match &self.content {
            Content::Text { buffer, snapshot } => {
                let mut copy =
                    TextBuffer::new_remote_preview(&buffer.text(), Path::new(&self.path));
                if self.interactive {
                    let state = buffer.view(PREVIEW_VIEW).workspace_state();
                    copy.restore_view(
                        PREVIEW_VIEW,
                        &state.ranges,
                        state.primary,
                        &state.mode,
                        state.scroll,
                        state.horizontal_scroll,
                    )?;
                }
                Content::Text {
                    buffer: copy,
                    snapshot: snapshot.clone(),
                }
            }
            Content::Rows {
                rows,
                columns,
                scope,
                items,
            } => Content::Rows {
                rows: rows.clone(),
                columns: columns.clone(),
                scope,
                items: items.clone(),
            },
            Content::Diff(diff) => Content::Diff(DiffPreview {
                diff: diff.diff.clone(),
                presentation: diff.presentation,
                selection: diff.selection.clone(),
                follow_selection: diff.follow_selection,
                show_search_match: false,
                search: None,
                text: diff.text.as_ref().map(DiffText::split).transpose()?,
            }),
        };
        Ok(Self {
            id: self.id.clone(),
            path: self.path.clone(),
            header: self.header.clone(),
            loading: self.loading,
            interactive: self.interactive,
            key_scope: self.key_scope.clone(),
            content,
            viewport: PreviewViewport {
                scroll: self.viewport.scroll,
                horizontal_scroll: self.viewport.horizontal_scroll,
                ..Default::default()
            },
            area: None,
            text_body: None,
            cursor: None,
        })
    }

    fn scroll(&mut self, horizontal: isize, vertical: isize) {
        if self.interactive
            && let Some(buffer) = self.content.text_buffer()
        {
            buffer.scroll_view(PREVIEW_VIEW, horizontal, vertical);
        }
        self.viewport.scroll = self.viewport.scroll.saturating_add_signed(vertical);
        self.viewport.horizontal_scroll = self
            .viewport
            .horizontal_scroll
            .saturating_add_signed(horizontal);
        if let Content::Diff(diff) = &mut self.content {
            diff.follow_selection = false;
        }
    }

    fn new(pane: PreviewPane, root: &Path, old: &mut Vec<Self>) -> Self {
        let (id, path, header, loading, content, interactive, key_scope) = match pane {
            PreviewPane::Surface {
                id,
                path,
                header,
                loading,
                content,
            } => (id, path, header, loading, content, false, None),
            PreviewPane::View {
                id,
                path,
                header,
                loading,
                content,
                key_scope,
            } => (id, path, header, loading, content, true, key_scope),
        };
        let previous = if let Some(index) = old
            .iter()
            .position(|pane| pane.id == id && pane.path == path && pane.interactive == interactive)
        {
            let mut pane = old.swap_remove(index);
            let incoming = match &content {
                PreviewContent::Text { text } => Some((text, None)),
                PreviewContent::Snapshot { snapshot } => Some((&snapshot.text, Some(&snapshot.id))),
                _ => None,
            };
            let retain_content = if let (Content::Text { buffer, snapshot }, Some((text, identity))) =
                (&mut pane.content, incoming)
                && snapshot.as_ref() == identity
            {
                buffer
                    .replace_readonly(text)
                    .expect("preview buffers are read-only");
                true
            } else if let Content::Diff(current) = &mut pane.content {
                let unchanged = match &content {
                    PreviewContent::Diff { text } => {
                        current.diff.source.is_none() && current.diff.raw == *text
                    }
                    PreviewContent::GitDiff { diff } => current.diff.matches_git(diff),
                    _ => false,
                };
                if !unchanged {
                    current.cancel_search(&mut pane.viewport);
                }
                unchanged
            } else {
                false
            };
            if retain_content {
                pane.area = None;
                pane.text_body = None;
                pane.header = header;
                pane.loading = loading;
                pane.key_scope = key_scope;
                return pane;
            }
            Some(pane)
        } else {
            None
        };
        let mut content = Content::new(content, &path, root);
        if interactive && let Content::Text { buffer, .. } = &mut content {
            buffer.ensure_view(PREVIEW_VIEW);
        }
        let mut viewport = PreviewViewport::default();
        if let Content::Diff(diff) = &content
            && diff.presentation == Presentation::Raw
            && diff.text.is_none()
        {
            viewport.scroll = diff
                .diff
                .index
                .rows
                .iter()
                .position(|row| row.hunk.is_some())
                .unwrap_or(0);
        }
        if let Some(previous) = previous {
            if let (Content::Diff(previous_diff), Content::Diff(next)) =
                (&previous.content, &mut content)
            {
                next.presentation = if previous_diff.presentation == Presentation::Rendered
                    && next.diff.rendered.is_none()
                {
                    Presentation::Raw
                } else {
                    previous_diff.presentation
                };
                next.selection = previous_diff.patch_selection_at_cursor();
                next.selection.reconcile(
                    &previous_diff.diff,
                    &next.diff,
                    previous_diff.presentation,
                    next.presentation,
                );
                next.follow_selection = previous_diff.follow_selection;
                viewport = previous.viewport;
                if next.presentation == Presentation::Rendered {
                    next.text = None;
                } else if let Some(text) = &mut next.text {
                    text.goto_raw(next.selection.row());
                } else if previous_diff.text.is_some() {
                    next.text = DiffText::new(&next.diff, next.selection.row());
                }
                if !next.follow_selection
                    && let Some(text) = &mut next.text
                {
                    text.buffer.scroll_view(
                        PREVIEW_VIEW,
                        viewport.horizontal_scroll.min(isize::MAX as usize) as isize,
                        viewport.scroll.min(isize::MAX as usize) as isize,
                    );
                }
            } else if let (Content::Rows { .. }, Content::Rows { .. }) =
                (&previous.content, &content)
            {
                viewport = previous.viewport;
            }
        }
        Self {
            id,
            content,
            cursor: None,
            path,
            header,
            loading,
            interactive,
            key_scope,
            viewport,
            area: None,
            text_body: None,
        }
    }

    fn render(
        &mut self,
        area: PreviewArea,
        focused: bool,
        wrap: bool,
        styles: &mut HashMap<String, TextStyle>,
        config: Option<&zess_plugin::StatusConfig>,
        statuslines: &mut crate::statusline::Statuslines,
        subscription: u64,
        generation: u64,
        group_loading: Option<bool>,
    ) -> Vec<FrameRow> {
        self.area = Some(area);
        self.cursor = None;
        self.text_body = None;
        if area.width == 0 || area.height == 0 {
            return Vec::new();
        }
        let kind = self.content.view_kind();
        let options = config.and_then(|config| config.view_options.get(kind));
        let status_target = Target::Preview {
            subscription,
            slot: self.id.clone(),
        };
        let loading = group_loading.unwrap_or_else(|| {
            statuslines.show_loading(
                &status_target,
                self.loading.then_some(LoadingScope::View(generation)),
            )
        });
        let status_name = options
            .and_then(|options| options.get("statusline"))
            .and_then(Value::as_str)
            .unwrap_or("default");
        let mut rows = Vec::new();
        let mut header = self.header.clone();
        if loading && !self.interactive {
            header.push_str(loading_text(config, options));
        }
        if !header.is_empty() {
            rows.push(row(fit(&header, area.width), header_style(options)));
        }
        let status_height =
            usize::from(self.interactive && !status_name.is_empty() && rows.len() < area.height);
        self.viewport.width = area.width;
        self.viewport.height = area.height.saturating_sub(rows.len() + status_height);
        let height = self.viewport.height;
        match &mut self.content {
            Content::Text { buffer, .. } => {
                if self.interactive {
                    let gutter =
                        gutter_width(options, buffer.line_count().to_string().len(), area.width);
                    let body = PreviewArea {
                        x: area.x + gutter,
                        y: area.y + rows.len(),
                        width: area.width - gutter,
                        height,
                    };
                    self.text_body = Some(body);
                    let render = buffer.render(PREVIEW_VIEW, body.width, body.height, focused);
                    let line = buffer.view(PREVIEW_VIEW).cursor().0;
                    self.viewport.scroll = render.scroll;
                    self.viewport.horizontal_scroll = buffer.view(PREVIEW_VIEW).horizontal_scroll();
                    self.viewport.hit_positions = render.hit_positions;
                    self.cursor = render.cursor.and_then(|(x, y)| {
                        Some((
                            u16::try_from(body.x + usize::from(x)).ok()?,
                            u16::try_from(body.y + usize::from(y)).ok()?,
                        ))
                    });
                    for (i, mut row) in render.rows.into_iter().enumerate() {
                        let number = render.scroll + i + 1;
                        if gutter > 0 {
                            row.spans.insert(
                                0,
                                span(
                                    fit(
                                        &format!("{number:>digits$} ", digits = gutter - 1),
                                        gutter,
                                    ),
                                    if focused && line + 1 == number {
                                        "linenr.current"
                                    } else {
                                        "linenr"
                                    },
                                ),
                            );
                        }
                        rows.push(row);
                    }
                } else {
                    rows.extend(buffer.render_preview(
                        &mut self.viewport,
                        area.width,
                        height,
                        wrap,
                    ));
                }
            }
            Content::Rows {
                rows: items,
                columns,
                items: selection,
                ..
            } => {
                self.viewport.scroll = self
                    .viewport
                    .scroll
                    .min(items.len().saturating_sub(height.max(1)));
                self.viewport.horizontal_scroll = self
                    .viewport
                    .horizontal_scroll
                    .min(columns.horizontal_scroll_limit(area.width));
                let selected = selection
                    .as_ref()
                    .filter(|_| focused)
                    .map_or_default(|selection| {
                        let range = selection.primary.min(selection.anchor)
                            ..=selection.primary.max(selection.anchor);
                        items
                            .get(range)
                            .unwrap_or_default()
                            .iter()
                            .map(|row| row.id.clone())
                            .collect::<Vec<_>>()
                    });
                rows.extend(item_rows(items, columns, &self.viewport, &selected, None));
            }
            Content::Diff(diff) if self.interactive && diff.text.is_some() => {
                let text = diff.text.as_mut().unwrap();
                let layout =
                    DiffRowLayout::new(area.width, options, Some(diff.diff.line_number_width))
                        .with_change_gutter();
                let body = PreviewArea {
                    x: area.x + layout.body_start(),
                    y: area.y + rows.len(),
                    width: layout.body_width(),
                    height,
                };
                self.text_body = Some(body);
                let render = text
                    .buffer
                    .render(PREVIEW_VIEW, body.width, height, focused);
                self.viewport.scroll = render.scroll;
                self.viewport.horizontal_scroll =
                    text.buffer.view(PREVIEW_VIEW).horizontal_scroll();
                self.viewport.hit_positions = render.hit_positions;
                self.cursor = render.cursor.map(|(x, y)| {
                    (
                        (body.x + usize::from(x)) as u16,
                        (body.y + usize::from(y)) as u16,
                    )
                });
                let patch_selected = text.patch_selected();
                for (i, row) in render.rows.into_iter().enumerate() {
                    let Some(raw) = text.raw_row(render.scroll + i) else {
                        rows.push(row);
                        continue;
                    };
                    let metadata = &diff.diff.index.rows[raw];
                    let change = match metadata.kind {
                        Some(LineKind::Addition) => Some(ChangedLine::Added),
                        Some(LineKind::Deletion) => Some(ChangedLine::Deleted),
                        _ => None,
                    };
                    let mut spans = row.spans;
                    if let Some(change) = change {
                        change.paint(&mut spans, body.width);
                    }
                    rows.push(layout.render(
                        spans,
                        "",
                        metadata.new_line.or(metadata.old_line),
                        change,
                        0,
                        focused && patch_selected && diff.selection.contains(&diff.diff.index, raw),
                    ));
                }
            }
            Content::Diff(diff) => {
                rows.extend(diff.render(
                    &mut self.viewport,
                    focused,
                    self.interactive,
                    options,
                    styles,
                ));
            }
        }
        rows.resize_with(area.height - status_height, FrameRow::default);
        if status_height > 0 {
            use zess_plugin::{StatusContent, StatusContext, StatusPosition};
            let (mode, content) = match &self.content {
                Content::Text { buffer, .. } => {
                    let view = buffer.view(PREVIEW_VIEW);
                    let (line, column) = view.cursor();
                    (
                        view.mode(),
                        StatusContent::Text {
                            position: StatusPosition {
                                row: line + 1,
                                column: column + 1,
                            },
                            selection_count: view.selection_count(),
                            encoding: "UTF-8".into(),
                        },
                    )
                }
                Content::Diff(diff) => {
                    let metadata = if let Some(text) = &diff.text {
                        text.cursor_raw_row().map(|raw| &diff.diff.index.rows[raw])
                    } else {
                        diff.selection
                            .row()
                            .and_then(|i| diff.diff.index(diff.presentation).rows.get(i))
                    };
                    let mode = if let Some(text) = &diff.text
                        && !text.patch_selected()
                    {
                        text.buffer.view(PREVIEW_VIEW).mode()
                    } else if diff.presentation == Presentation::Rendered
                        && !diff.diff.mapped_rendering()
                    {
                        "browse"
                    } else {
                        match &diff.selection {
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
                Content::Rows {
                    rows,
                    items: Some(items),
                    ..
                } => (
                    if items.selecting { "select" } else { "normal" },
                    StatusContent::Items {
                        selection_count: if rows.is_empty() {
                            0
                        } else {
                            items.primary.abs_diff(items.anchor) + 1
                        },
                        primary: rows.get(items.primary).map(|row| row.id.clone()),
                        item_count: rows.len(),
                    },
                ),
                Content::Rows { .. } => ("normal", StatusContent::None),
            };
            rows.push(FrameRow {
                spans: statuslines.render(
                    status_target,
                    config,
                    status_name,
                    StatusContext {
                        kind: kind.into(),
                        title: self.path.clone(),
                        active: focused,
                        loading,
                        width: area.width,
                        mode: Some(mode.into()),
                        options: options.cloned().unwrap_or_default(),
                        content,
                        ..StatusContext::default()
                    },
                    None,
                ),
            });
        }
        rows
    }
}

#[derive(Clone)]
struct PendingPreviewLayout {
    layout: PreviewLayout,
    slots: Vec<(String, String)>,
}

#[derive(Clone)]
enum PreviewPublication {
    Ready,
    Pending,
    Stale {
        expires_at: Instant,
        pending_layout: Option<PendingPreviewLayout>,
    },
}

pub(super) struct Previews {
    panes: Vec<Pane>,
    layout: PreviewLayout,
    area: Option<PreviewArea>,
    active: usize,
    focused: bool,
    dragging: Option<String>,
    publication: PreviewPublication,
    root: PathBuf,
}

impl Default for Previews {
    fn default() -> Self {
        Self {
            panes: Vec::new(),
            layout: PreviewLayout::Rows,
            area: None,
            active: 0,
            focused: false,
            dragging: None,
            publication: PreviewPublication::Ready,
            root: PathBuf::new(),
        }
    }
}

impl Previews {
    pub(super) fn split(&self) -> anyhow::Result<Self> {
        Ok(Self {
            panes: self
                .panes
                .iter()
                .map(Pane::split)
                .collect::<anyhow::Result<_>>()?,
            layout: self.layout,
            area: None,
            active: self.active,
            focused: self.focused,
            publication: self.publication.clone(),
            root: self.root.clone(),
            dragging: None,
        })
    }

    pub(super) fn focused_slot(&self) -> Option<&str> {
        self.focused
            .then(|| self.panes.get(self.active))?
            .map(|pane| pane.id.as_str())
    }

    pub(super) fn live_diff_candidate(&self) -> Option<(&str, usize, bool)> {
        if !matches!(self.publication, PreviewPublication::Ready) {
            return None;
        }
        let pane = self
            .panes
            .iter()
            .find(|pane| pane.id == DiffSide::Unstaged.as_str() && !pane.loading)?;
        let Content::Diff(preview) = &pane.content else {
            return None;
        };
        let [file] = preview.diff.files.as_slice() else {
            return None;
        };
        if preview.diff.source
            != Some(zess_git::DiffSource::Changes {
                side: DiffSide::Unstaged,
            })
        {
            return None;
        }
        let rows = &preview.diff.index.rows;
        if !rows.iter().any(|row| row.new_line.is_some()) {
            return None;
        }
        let line = preview
            .diff
            .index
            .rows
            .iter()
            .filter(|row| matches!(row.kind, Some(LineKind::Addition | LineKind::Deletion)))
            .find_map(|row| row.source_line)?;
        Some((&file.target.path, line, preview.diff.rendered.is_some()))
    }

    pub(super) fn focus_live_diff(&mut self) {
        if let Some(index) = self
            .panes
            .iter()
            .position(|pane| pane.id == DiffSide::Unstaged.as_str())
            && (!self.focused || self.active != index)
        {
            self.leave();
            self.active = index;
            self.focus();
        }
    }

    pub(super) fn has_live_diff_slot(&self) -> bool {
        self.panes
            .iter()
            .any(|pane| pane.id == DiffSide::Unstaged.as_str())
    }

    pub(super) fn diff_search_kind(&self) -> Option<TextPromptKind> {
        if self.focused
            && let Content::Diff(diff) = &self.panes.get(self.active)?.content
        {
            return Some(diff.search.as_ref()?.kind());
        }
        None
    }

    pub(super) fn event_selection(&self) -> Option<zess_protocol::editor_events::EditorSelection> {
        use zess_protocol::editor_events::{DiffSelection, EditorSelection};
        let pane = self
            .panes
            .get(self.active)
            .filter(|_| self.focused && !self.retains_stale_content())?;
        Some(match &pane.content {
            Content::Text { buffer, .. } => EditorSelection::Text {
                cursors: buffer.selections(PREVIEW_VIEW),
            },
            Content::Diff(preview)
                if preview
                    .text
                    .as_ref()
                    .is_some_and(|text| !text.patch_selected()) =>
            {
                EditorSelection::Text {
                    cursors: preview
                        .text
                        .as_ref()
                        .unwrap()
                        .buffer
                        .selections(PREVIEW_VIEW),
                }
            }
            Content::Diff(preview) => {
                let rows = preview
                    .selection
                    .rows(preview.diff.index(preview.presentation));
                EditorSelection::Diff {
                    diff_selection: DiffSelection {
                        row: preview.selection.row(),
                        start_row: rows.as_ref().map(|range| *range.start()),
                        end_row: rows.as_ref().map(|range| *range.end()),
                    },
                }
            }
            Content::Rows { items, rows, .. } => {
                let mut selection = zess_plugin::ItemSelection::default();
                if let Some(items) = items {
                    selection.primary = rows.get(items.primary).map(|row| row.id.clone());
                    selection.anchor = rows.get(items.anchor).map(|row| row.id.clone());
                    let start = items.primary.min(items.anchor);
                    let end = items.primary.max(items.anchor);
                    if let Some(selected) = rows.get(start..=end) {
                        selection.selected = selected.iter().map(|row| row.id.clone()).collect();
                    }
                }
                EditorSelection::Items { selection }
            }
        })
    }

    pub(super) fn set_root(&mut self, path: &str) {
        self.root = path.into();
    }

    pub(super) fn scope(&self) -> Option<&str> {
        if !self.focused {
            return None;
        }
        let pane = self.panes.get(self.active)?;
        Some(
            pane.key_scope
                .as_deref()
                .unwrap_or_else(|| pane.content.scope()),
        )
    }

    pub(super) fn kind(&self) -> Option<&str> {
        if !self.focused {
            return None;
        }
        self.panes.get(self.active).map(|pane| pane.content.scope())
    }

    pub(super) fn mode(&self) -> Option<&str> {
        if !self.focused {
            return None;
        }
        match &self.panes.get(self.active)?.content {
            Content::Text { buffer, .. } => Some(buffer.view(PREVIEW_VIEW).mode()),
            Content::Diff(diff) => diff.text.as_ref().map_or(Some("normal"), |text| {
                Some(text.buffer.view(PREVIEW_VIEW).mode())
            }),
            Content::Rows {
                items: Some(items), ..
            } if items.selecting => Some("select"),
            Content::Rows { .. } => Some("normal"),
        }
    }

    pub(super) fn poll_syntax(&mut self) -> bool {
        let mut changed = false;
        for pane in &mut self.panes {
            if let Content::Text { buffer, .. } = &mut pane.content {
                changed |= buffer.poll_syntax();
            }
        }
        changed
    }

    pub(super) fn text_view(&mut self) -> Option<(&mut TextBuffer, u64)> {
        if !self.focused {
            return None;
        }
        let buffer = self.panes.get_mut(self.active)?.content.text_buffer()?;
        Some((buffer, PREVIEW_VIEW))
    }

    fn retain_patch_selection(&mut self) {
        if let Some(pane) = self.panes.get_mut(self.active)
            && let Content::Diff(diff) = &mut pane.content
            && let Some(text) = &mut diff.text
            && !text.patch_selected()
        {
            text.patch_selection = None;
        }
    }

    pub(super) fn text_command(
        &mut self,
        name: &str,
        count: usize,
    ) -> Option<anyhow::Result<TextEffect>> {
        let command = TextCommand::parse(name)?;
        let (text, view) = self.text_view()?;
        if count > 1 {
            for digit in count.to_string().bytes() {
                text.push_command_count(view, digit - b'0');
            }
        }
        let result = text.execute(view, command);
        self.retain_patch_selection();
        Some(result)
    }

    pub(super) fn text_input(&mut self, key: &str) -> Option<anyhow::Result<TextEffect>> {
        let (text, view) = self.text_view()?;
        let result = text.input_text(view, key);
        self.retain_patch_selection();
        Some(result)
    }

    pub(super) fn paste(&mut self, text: &str) -> Option<anyhow::Result<TextEffect>> {
        let (buffer, view) = self.text_view()?;
        Some(buffer.paste_text(view, text))
    }

    pub(super) fn snapshot(&self) -> Option<PreviewPosition> {
        let pane = self.panes.get(self.active)?;
        Some(PreviewPosition {
            slot: pane.id.clone(),
            scroll: pane.viewport.scroll,
            horizontal_scroll: pane.viewport.horizontal_scroll,
            focused: self.focused,
        })
    }

    pub(super) fn restore(&mut self, position: &PreviewPosition) -> bool {
        let Some(index) = self
            .panes
            .iter()
            .position(|pane| pane.id == position.slot && !pane.loading)
        else {
            return false;
        };
        self.active = index;
        if position.focused {
            self.focus();
        } else {
            self.leave();
        }
        let pane = &mut self.panes[index];
        if pane.interactive
            && let Some(buffer) = pane.content.text_buffer()
        {
            let view = buffer.view(PREVIEW_VIEW);
            let offset = |value: usize| isize::try_from(value).unwrap_or(isize::MAX);
            let horizontal = offset(position.horizontal_scroll) - offset(view.horizontal_scroll());
            let vertical = offset(position.scroll) - offset(view.scroll());
            buffer.scroll_view(PREVIEW_VIEW, horizontal, vertical);
        }
        pane.viewport.scroll = position.scroll;
        pane.viewport.horizontal_scroll = position.horizontal_scroll;
        if let Content::Diff(diff) = &mut pane.content {
            diff.follow_selection = false;
        }
        true
    }

    pub(super) fn leave(&mut self) -> bool {
        if !self.focused {
            return false;
        }
        if let Some(pane) = self.panes.get_mut(self.active)
            && let Content::Diff(diff) = &mut pane.content
        {
            diff.deactivate(&mut pane.viewport);
        }
        self.focused = false;
        true
    }

    pub(super) fn focus(&mut self) -> bool {
        if self.retains_stale_content() {
            return false;
        }
        let Some(pane) = self
            .panes
            .get_mut(self.active)
            .filter(|pane| pane.interactive)
        else {
            return false;
        };
        self.focused = true;
        if let Content::Diff(diff) = &mut pane.content {
            diff.activate(&mut pane.viewport);
        }
        true
    }

    pub(super) fn mouse(&mut self, event: &zess_ui::MouseEvent, scroll_lines: usize) -> bool {
        use zess_ui::MouseKind;

        let extend = event.kind == MouseKind::Drag;
        if event.kind == MouseKind::Release {
            return self.dragging.take().is_some();
        }
        if !extend {
            self.dragging = None;
        }
        let (x, y) = (usize::from(event.column), usize::from(event.row));
        if self.retains_stale_content() {
            return self.area.is_some_and(|area| area.contains(x, y));
        }
        let Some(index) = self
            .panes
            .iter()
            .position(|pane| pane.area.is_some_and(|area| area.contains(x, y)))
        else {
            return extend && self.dragging.is_some();
        };
        let pane = &mut self.panes[index];
        if matches!(event.kind, MouseKind::ScrollUp | MouseKind::ScrollDown) {
            let lines = isize::try_from(scroll_lines).unwrap_or(isize::MAX);
            pane.scroll(
                0,
                if event.kind == MouseKind::ScrollUp {
                    -lines
                } else {
                    lines
                },
            );
            return true;
        }
        if extend && self.dragging.as_ref() != Some(&pane.id) {
            return true;
        }
        let area = pane.area.expect("hit testing found this pane");
        let body = area.y + usize::from(!pane.header.is_empty());
        let row = y
            .checked_sub(body)
            .filter(|&row| row < pane.viewport.height)
            .map(|row| pane.viewport.scroll + row);
        let (diff_row, switches_to_raw) = match &pane.content {
            Content::Diff(diff) if diff.text.is_some() => {
                (row.and_then(|row| diff.text.as_ref()?.raw_row(row)), false)
            }
            Content::Diff(diff)
                if diff.presentation == Presentation::Rendered && !diff.diff.mapped_rendering() =>
            {
                (
                    row.and_then(|row| diff.diff.raw_selection_at_rendered(row).row()),
                    true,
                )
            }
            _ => (row, false),
        };
        if !extend {
            if self.active != index {
                self.leave();
            }
            self.active = index;
            self.focus();
        }
        let pane = &mut self.panes[index];
        if !pane.interactive {
            return true;
        }
        let selected = match &mut pane.content {
            Content::Text { buffer, .. } => {
                let pos = pane
                    .text_body
                    .filter(|body| body.contains(x, y))
                    .and_then(|body| {
                        pane.viewport
                            .hit_positions
                            .get(y - body.y)?
                            .get(x - body.x)
                            .copied()
                    });
                if let Some(pos) = pos {
                    buffer.select_at(PREVIEW_VIEW, pos, extend);
                }
                pos.is_some()
            }
            Content::Diff(diff) => {
                let selected = diff_row.is_some_and(|row| {
                    diff.selection
                        .select_at(diff.diff.index(diff.presentation), row, extend)
                });
                if selected {
                    diff.follow_selection = extend || switches_to_raw;
                    diff.show_search_match = false;
                    if let Some(text) = &mut diff.text {
                        let position = pane
                            .text_body
                            .filter(|body| body.contains(x, y))
                            .and_then(|body| {
                                pane.viewport.hit_positions.get(y - body.y)?.get(x - body.x)
                            })
                            .copied();
                        if let Some(position) = position {
                            text.buffer.select_at(PREVIEW_VIEW, position, extend);
                            text.mark_patch_selection();
                        } else {
                            text.goto_raw(diff.selection.row());
                        }
                    }
                }
                selected
            }
            Content::Rows {
                rows,
                items: Some(items),
                ..
            } => {
                if let Some(row) =
                    row.filter(|&row| rows.get(row).is_some_and(|item| !item.id.is_empty()))
                {
                    if !extend {
                        items.anchor = row;
                    }
                    items.primary = row;
                    true
                } else {
                    false
                }
            }
            Content::Rows { .. } => false,
        };
        if selected && !extend {
            self.dragging = Some(pane.id.clone());
        }
        true
    }

    pub(super) fn replace(&mut self, panes: Vec<PreviewPane>, layout: PreviewLayout, focus: bool) {
        let previous = self.snapshot();
        let mut old = std::mem::take(&mut self.panes);
        let dragged_diff = self.dragging.take().and_then(|id| {
            let pane = old.iter().find(|pane| pane.id == id)?;
            let Content::Diff(preview) = &pane.content else {
                return None;
            };
            Some((id, Rc::clone(&preview.diff)))
        });
        self.panes = panes
            .into_iter()
            .map(|pane| Pane::new(pane, &self.root, &mut old))
            .collect();
        self.dragging = dragged_diff.and_then(|(id, diff)| {
            self.panes
                .iter()
                .any(|pane| {
                    pane.id == id
                        && matches!(&pane.content, Content::Diff(preview) if Rc::ptr_eq(&preview.diff, &diff))
                })
                .then_some(id)
        });
        self.layout = layout;
        let retained = previous
            .as_ref()
            .and_then(|p| self.panes.iter().position(|pane| pane.id == p.slot));
        self.active = retained.unwrap_or(0);
        self.focused &=
            retained.is_some() && self.panes.get(self.active).is_some_and(|p| p.interactive);
        self.confirm(focus);
    }

    pub(super) fn confirm(&mut self, focus: bool) {
        self.publication = PreviewPublication::Ready;
        if focus {
            self.focus();
        }
    }

    pub(super) fn single(&mut self, path: String, content: PreviewContent, focus: bool) {
        self.replace(
            vec![PreviewPane::View {
                id: "main".into(),
                path,
                header: String::new(),
                loading: false,
                content,
                key_scope: None,
            }],
            PreviewLayout::Rows,
            focus,
        );
    }

    pub(super) fn clear_file_preview(&mut self) {
        if self.panes.iter().any(|pane| !pane.path.is_empty()) {
            self.replace(
                vec![PreviewPane::Surface {
                    id: "main".into(),
                    path: String::new(),
                    content: PreviewContent::Directory {
                        rows: Vec::new(),
                        column_alignment: zess_ui::ColumnAlignment::default(),
                    },
                    header: String::new(),
                    loading: false,
                }],
                PreviewLayout::Rows,
                false,
            );
        }
    }

    pub(super) fn configure(&mut self, header: String, key_scope: Option<String>) {
        for pane in &mut self.panes {
            pane.header.clone_from(&header);
            if pane.interactive {
                pane.key_scope.clone_from(&key_scope);
            }
        }
    }

    pub(super) fn pending(&mut self) {
        if matches!(self.publication, PreviewPublication::Ready) {
            self.publication = PreviewPublication::Pending;
        }
    }

    pub(super) fn await_selection(&mut self, same_item: bool, now: Instant) {
        if let PreviewPublication::Stale { pending_layout, .. } = &mut self.publication {
            *pending_layout = None;
        } else if !same_item
            && !self.panes.is_empty()
            && matches!(self.publication, PreviewPublication::Pending)
        {
            self.publication = PreviewPublication::Stale {
                expires_at: now + STALE_GIT_PREVIEW_GRACE,
                pending_layout: None,
            };
        }
    }

    pub(super) fn set_pending_layout(&mut self, panes: Vec<PreviewPane>, layout: PreviewLayout) {
        let PreviewPublication::Stale { pending_layout, .. } = &mut self.publication else {
            unreachable!("pending layout is shown in place of stale preview geometry");
        };
        let slots = panes
            .into_iter()
            .map(|pane| match pane {
                PreviewPane::Surface { id, header, .. } | PreviewPane::View { id, header, .. } => {
                    (id, header)
                }
            })
            .collect();
        *pending_layout = Some(PendingPreviewLayout { layout, slots });
    }

    pub(super) fn retains_stale_content(&self) -> bool {
        matches!(self.publication, PreviewPublication::Stale { .. })
    }

    pub(super) fn ensure_loading_pane(&mut self) {
        if self.panes.is_empty() {
            self.panes.push(Pane::new(
                PreviewPane::Surface {
                    id: "main".into(),
                    path: String::new(),
                    header: String::new(),
                    loading: true,
                    content: PreviewContent::Unsupported {
                        message: String::new(),
                    },
                },
                &self.root,
                &mut Vec::new(),
            ));
        }
    }

    pub(super) fn command(&mut self, name: &str, count: usize) -> bool {
        let name = if matches!(name, "q" | "q!" | "quit" | "quit!")
            && matches!(self.kind(), Some("diff" | "diff-text"))
        {
            "preview.return"
        } else {
            name
        };
        if self.retains_stale_content() && name != "preview.return" {
            return false;
        }
        let count = count.clamp(1, isize::MAX.unsigned_abs());
        match name {
            "preview.focus" => self.focus(),
            "preview.return" => self.leave(),
            "preview.move-left" | "preview.move-right" | "preview.move-up"
            | "preview.move-down" => {
                let step =
                    isize::try_from(count).expect("the preview count is clamped to isize::MAX");
                let (horizontal, vertical) = match name {
                    "preview.move-left" => (-step, 0),
                    "preview.move-right" => (step, 0),
                    "preview.move-up" => (0, -step),
                    _ => (0, step),
                };
                if let Some(pane) = self.panes.get_mut(self.active) {
                    pane.scroll(horizontal, vertical);
                }
                true
            }
            _ if self.focused => {
                let Some(pane) = self.panes.get_mut(self.active) else {
                    return false;
                };
                match &mut pane.content {
                    Content::Diff(diff) if name == "diff.toggle-text" => {
                        let toggled = diff.toggle_text(&mut pane.viewport);
                        if toggled {
                            self.dragging = None;
                        }
                        toggled
                    }
                    Content::Diff(diff) => diff.command(name, count as usize, pane.viewport.height),
                    Content::Rows {
                        items: Some(selection),
                        rows,
                        ..
                    } => selection.command(name, count, rows, &mut pane.viewport),
                    _ => false,
                }
            }
            _ => false,
        }
    }
}

pub(super) fn put_row(frame: &mut Frame, area: PreviewArea, row: FrameRow) {
    let Some(out) = frame.rows.get_mut(area.y) else {
        return;
    };
    let used = spans_width(&out.spans);
    if used < area.x {
        out.spans.push(span(
            format!("{}│", " ".repeat(area.x - used - 1)),
            "window",
        ));
    }
    out.spans.extend(clip_spans(row.spans, area.width));
}

pub(super) fn put_rows(frame: &mut Frame, area: PreviewArea, rows: Vec<FrameRow>) {
    for (offset, row) in rows.into_iter().take(area.height).enumerate() {
        put_row(
            frame,
            PreviewArea {
                y: area.y + offset,
                ..area
            },
            row,
        );
    }
}

pub(super) fn tab_label(tab: &zess_ui::DisplayTab) -> String {
    if tab.active {
        format!("[{}]", tab.label)
    } else {
        tab.label.clone()
    }
}

pub(super) fn render(
    frame: &mut Frame,
    page: &mut Page,
    config: Option<&StatusConfig>,
    statuslines: &mut Statuslines,
    subscription: Option<u64>,
    focused: bool,
    mut documents: Option<&mut Documents>,
) {
    let item_area = page.item_rows(frame.height);
    let git_preview = page.is_git();
    let live_diff_visible = page.live_diff_visible();
    let Page {
        position,
        display,
        columns,
        item_count,
        identity,
        options,
        previews,
        modified,
        jump,
        generation,
        live_diff,
        ..
    } = page;
    let kind = position.source.kind.as_str();
    let options = if identity.is_none() {
        config
            .and_then(|config| config.view_options.get(kind))
            .unwrap_or(options)
    } else {
        options
    };
    let selection = &position.selection;
    let available = PreviewArea {
        x: 0,
        y: 0,
        width: frame.width.into(),
        height: usize::from(frame.height.saturating_sub(1)),
    };
    frame.rows = vec![FrameRow::default(); available.height];
    frame.cursor = None;
    let (main, preview) = if previews.panes.is_empty() {
        (available, None)
    } else {
        let (main, preview) = available.split_preview();
        (main, Some(preview))
    };
    if main.width != 0 && main.height != 0 {
        let inset = display.right_inset.min(main.width.saturating_sub(1));
        let width = main.width - inset;
        let mut rows = Vec::new();
        let status_name = options
            .get("statusline")
            .and_then(Value::as_str)
            .unwrap_or("default");
        let status = !status_name.is_empty();
        let mut labels: Vec<_> = display.tabs.iter().map(tab_label).collect();
        if !display.header.is_empty() {
            labels.push(display.header.clone());
        }
        if item_area.start != 0 {
            rows.push(row(
                fit(&labels.join("  "), width),
                header_style(Some(options)),
            ));
        }
        let viewport = PreviewViewport {
            scroll: position.scroll,
            horizontal_scroll: position.horizontal_scroll,
            width,
            height: item_area.len(),
            ..PreviewViewport::default()
        };
        let selected = if previews.focused {
            &[][..]
        } else {
            &selection.selected
        };
        rows.extend(item_rows(
            &display.rows,
            columns,
            &viewport,
            selected,
            jump.as_ref(),
        ));
        rows.resize_with(main.height - usize::from(status), FrameRow::default);
        if status {
            let git = &display.status["git"];
            let writing = display.loading
                && (git["write_command"].is_string() || git["write_epoch"].is_u64());
            let pending = if writing {
                None
            } else if identity.is_none() {
                Some(LoadingScope::View(*generation))
            } else if display.loading {
                Some(if let Some(query) = git["query_id"].as_u64() {
                    LoadingScope::GitQuery {
                        generation: *generation,
                        query,
                    }
                } else {
                    LoadingScope::View(*generation)
                })
            } else {
                None
            };
            let status_target = subscription.map(Target::Page);
            let loading = status_target.as_ref().map_or(display.loading, |target| {
                statuslines.show_loading(target, pending) || writing
            });
            let active = focused && !previews.focused;
            let title = if display.title.is_empty() {
                kind
            } else {
                &display.title
            };
            let mut spans = if let (Some(identity), Some(status_target), Some(config)) =
                (identity.as_ref(), status_target, config)
            {
                let context = StatusContext {
                    kind: kind.into(),
                    title: title.into(),
                    active,
                    modified: *modified,
                    loading,
                    view_id: identity.view_id,
                    buffer_id: identity.buffer_id,
                    width: main.width,
                    right_inset: inset,
                    mode: Some(position.mode.clone()),
                    options: options.clone(),
                    plugin_status: display.status.clone(),
                    plugin_status_data: display.status_data.clone(),
                    content: StatusContent::Items {
                        selection_count: selection.selected.len(),
                        primary: selection.primary.clone(),
                        item_count: *item_count,
                    },
                };
                statuslines.render(status_target, Some(config), status_name, context, None)
            } else {
                Vec::new()
            };
            if spans.is_empty() {
                let style = if active { "status" } else { "status.inactive" };
                let indicator = if loading && (identity.is_none() || config.is_none()) {
                    loading_text(config, Some(options))
                } else {
                    ""
                };
                spans.push(span(
                    fit(&format!(" {title}{indicator}"), main.width),
                    style,
                ));
            }
            rows.push(FrameRow { spans });
        }
        put_rows(frame, main, rows);
    }
    previews.area = preview;
    if let (Some(area), Some(subscription)) = (preview, subscription) {
        let now = statuslines.frame_time();
        let (expired, pending_layout) = match &previews.publication {
            PreviewPublication::Stale {
                expires_at,
                pending_layout,
            } => {
                if now < *expires_at {
                    statuslines.wake_at(*expires_at);
                }
                (now >= *expires_at, pending_layout.as_ref())
            }
            _ => (false, None),
        };
        let group_loading = git_preview.then(|| {
            let pending = !matches!(previews.publication, PreviewPublication::Ready)
                || previews.panes.iter().any(|pane| pane.loading);
            statuslines.show_loading(
                &Target::PreviewGroup(subscription),
                pending.then_some(LoadingScope::Preview),
            )
        });
        let (layout, count) = pending_layout
            .map_or((previews.layout, previews.panes.len()), |pending| {
                (pending.layout, pending.slots.len())
            });
        let areas = layout.rectangles(area, count);
        let wrap = kind == "files"
            && options
                .get("preview-wrap")
                .and_then(Value::as_bool)
                .unwrap_or(true);
        for (index, area) in areas.into_iter().enumerate() {
            let loading = group_loading.map(|loading| loading && index == 0);
            let (pane, target_header) = if let Some(pending) = pending_layout {
                let (id, header) = &pending.slots[index];
                let pane = previews
                    .panes
                    .iter_mut()
                    .enumerate()
                    .find(|(_, pane)| &pane.id == id);
                (pane, Some(header.as_str()))
            } else {
                (Some((index, &mut previews.panes[index])), None)
            };
            if expired || pane.is_none() {
                let header = target_header
                    .or_else(|| pane.as_ref().map(|(_, pane)| pane.header.as_str()))
                    .unwrap_or_default();
                let mut rows = Vec::new();
                let kind = pane
                    .as_ref()
                    .map_or("diff", |(_, pane)| pane.content.view_kind());
                let options = config.and_then(|config| config.view_options.get(kind));
                if !header.is_empty() {
                    rows.push(row(fit(header, area.width), header_style(options)));
                }
                if loading == Some(true) {
                    let text = loading_text(config, options);
                    if !text.is_empty() {
                        rows.push(row(fit(text, area.width), "comment"));
                    }
                }
                rows.resize_with(area.height, FrameRow::default);
                put_rows(frame, area, rows);
                continue;
            }
            let (pane_index, pane) = pane.unwrap();
            if live_diff_visible
                && pane.id == DiffSide::Unstaged.as_str()
                && let (Some(editor), Some(documents)) =
                    (live_diff.as_mut(), documents.as_deref_mut())
            {
                pane.area = Some(area);
                let loading = statuslines.show_document_loading(
                    editor.pane,
                    documents.is_waiting_for_document(editor.pane.buffer_id),
                );
                let loading = if loading {
                    let options = config.and_then(|config| config.view_options.get("diff"));
                    loading_text(config, options)
                } else {
                    ""
                };
                editor.render(
                    frame,
                    area,
                    focused && previews.focused && previews.active == pane_index,
                    documents,
                    loading,
                );
                continue;
            }
            let scroll = pane.viewport.scroll;
            let horizontal_scroll = pane.viewport.horizontal_scroll;
            let rows = pane.render(
                area,
                focused && previews.focused && previews.active == pane_index,
                wrap,
                &mut frame.styles,
                config,
                statuslines,
                subscription,
                *generation,
                loading,
            );
            if pending_layout.is_some() {
                pane.viewport.scroll = scroll;
                pane.viewport.horizontal_scroll = horizontal_scroll;
            }
            if focused && previews.focused && previews.active == pane_index && pane.cursor.is_some()
            {
                frame.cursor = pane.cursor;
            }
            put_rows(frame, area, rows);
        }
    }
}
