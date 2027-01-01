mod diff_commands;
mod diff_preview;
mod patch;

pub(super) use diff_commands::PreviewSource;
use diff_preview::DiffPreview;

use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use serde_json::Value;
use zess_plugin::{
    DataCommand, DiffSelectionCommand, Direction, PreviewArea, PreviewContent, PreviewLayout,
    PreviewPane, StatusConfig, StatusContent, StatusContext,
};
use zess_protocol::workspace_view::pages::PreviewPosition;
use zess_text::diff::Diff;
use zess_text::{
    PreviewViewport, RenderResult, TextBuffer, TextCommand, TextEffect, TextPromptKind,
};
use zess_ui::{
    DisplayRow, Frame, FrameRow, RowColumns, Span, align_row, clip_spans, fit, skip_columns,
    spans_width,
};

use super::{
    Page,
    live_diff::{Layout, SectionSource},
};
use crate::items::ItemView;
use crate::presentation::{LineNumbers, gutter_width, header_style, line_number_text};
use crate::statusline::{LoadingScope, Statuslines, Target, loading_text};
use crate::workbench::JumpRestore;

pub(crate) fn preview_scroll_direction(name: &str) -> Option<Direction> {
    match name {
        "preview.move-left" => Some(Direction::Left),
        "preview.move-right" => Some(Direction::Right),
        "preview.move-up" => Some(Direction::Up),
        "preview.move-down" => Some(Direction::Down),
        _ => None,
    }
}

#[derive(PartialEq)]
pub(super) struct HistoryPreviewJump {
    path: String,
    content: HistoryContent,
}

impl HistoryPreviewJump {
    pub(super) const fn is_diff(&self) -> bool {
        matches!(self.content, HistoryContent::Diff { .. })
    }
}

#[derive(PartialEq)]
enum HistoryContent {
    Diff {
        commit: String,
        patch: Option<patch::PatchJump>,
        selection: zess_text::diff::Selection,
    },
    Items {
        primary: SummaryRow,
        anchor: SummaryRow,
        selecting: bool,
    },
}

#[derive(PartialEq)]
enum SummaryRow {
    File(String),
    // Counts and warnings have no file identity.
    Other(usize),
}

impl SummaryRow {
    fn capture(rows: &[DisplayRow], index: usize) -> Option<Self> {
        let id = &rows.get(index)?.id;
        if id.is_empty() {
            Some(Self::Other(index))
        } else {
            Some(Self::File(id.clone()))
        }
    }

    fn resolve(&self, rows: &[DisplayRow]) -> Option<usize> {
        match self {
            Self::File(id) => rows.iter().position(|row| row.id == *id),
            Self::Other(index) => rows.get(*index)?.id.is_empty().then_some(*index),
        }
    }
}

const STALE_GIT_PREVIEW_GRACE: Duration = Duration::from_millis(200);

fn statusline_name(options: Option<&Value>) -> &str {
    options
        .and_then(|options| options.get("statusline"))
        .and_then(Value::as_str)
        .unwrap_or("default")
}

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

pub(crate) fn item_rows<'a>(
    rows: &[DisplayRow],
    columns: &RowColumns,
    viewport: &PreviewViewport,
    selected: &'a [String],
    jump: Option<&'a zess_ui::ItemJump>,
) -> impl Iterator<Item = FrameRow> {
    item_rows_with_labels(rows, columns, viewport, selected, jump, |_| None)
}

fn item_rows_with_labels<'a>(
    rows: &[DisplayRow],
    columns: &RowColumns,
    viewport: &PreviewViewport,
    selected: &'a [String],
    jump: Option<&'a zess_ui::ItemJump>,
    label_style: impl Fn(&DisplayRow) -> Option<&'static str>,
) -> impl Iterator<Item = FrameRow> {
    let view = ItemView {
        scroll: viewport.scroll,
        height: viewport.height,
        selected,
        jump,
    };
    view.visible(rows.iter()).map(move |(index, row)| {
        let style = view.style(row);
        let mut spans = view.label(row, &style, label_style(row));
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
}

// Each preview source owns its buffer and one local view.
const PREVIEW_VIEW: u64 = 1;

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
        let Some(command) = DataCommand::parse(name) else {
            return false;
        };
        let target = match command {
            DataCommand::MoveUp => self.primary.saturating_sub(count),
            DataCommand::MoveDown => self.primary.saturating_add(count),
            DataCommand::GotoFirst => count.saturating_sub(1),
            DataCommand::GotoLast => rows.len().saturating_sub(1),
            DataCommand::PageHalfUp => self
                .primary
                .saturating_sub((viewport.height / 2).max(1).saturating_mul(count)),
            DataCommand::PageHalfDown => self
                .primary
                .saturating_add((viewport.height / 2).max(1).saturating_mul(count)),
            DataCommand::SelectMode => {
                self.selecting = !self.selecting;
                self.anchor = self.primary;
                return true;
            }
            DataCommand::KeepPrimary | DataCommand::Escape if self.selecting => {
                self.selecting = false;
                self.anchor = self.primary;
                return true;
            }
            DataCommand::SelectAll => {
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
        buffer: Box<TextBuffer>,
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
    fn new(content: PreviewContent, path: &str) -> Self {
        match content {
            PreviewContent::Text { text } => Self::Text {
                buffer: Box::new(TextBuffer::new_remote_preview(&text, Path::new(path))),
                snapshot: None,
            },
            PreviewContent::Snapshot { snapshot } => Self::Text {
                buffer: Box::new(TextBuffer::new_remote_preview(
                    &snapshot.text,
                    Path::new(&snapshot.id.path),
                )),
                snapshot: Some(snapshot.id),
            },
            PreviewContent::Diff { text } => Self::Diff(DiffPreview::new(Diff::new(text))),
            PreviewContent::GitDiff { diff } => Self::Diff(DiffPreview::new(Diff::from_git(diff))),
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
            Self::Diff(diff) => diff.text.as_mut().map(|text| text.buffer_mut()),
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

    fn status(&self) -> (&str, StatusContent) {
        match self {
            Content::Text { buffer, .. } => {
                let view = buffer.view(PREVIEW_VIEW);
                (
                    view.mode(),
                    StatusContent::text(view.cursor(), view.selection_count(), false),
                )
            }
            Content::Diff(diff) => diff.status(),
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
                    buffer: Box::new(copy),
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
            Content::Diff(diff) => Content::Diff(diff.split()?),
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
        self.viewport.scroll = match &self.content {
            Content::Diff(diff)
                if self.interactive
                    && let Some(text) = &diff.text =>
            {
                zess_ui::scroll_by_rows(
                    self.viewport.scroll,
                    vertical,
                    text.display_len(),
                    self.viewport.height,
                )
            }
            _ => self.viewport.scroll.saturating_add_signed(vertical),
        };
        self.viewport.horizontal_scroll = self
            .viewport
            .horizontal_scroll
            .saturating_add_signed(horizontal);
        if let Content::Diff(diff) = &mut self.content {
            diff.follow_selection = false;
        }
    }

    fn new(pane: PreviewPane, old: &mut Vec<Self>) -> Self {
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
                let unchanged = current.matches(&content);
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
        let mut content = Content::new(content, &path);
        if interactive && let Content::Text { buffer, .. } = &mut content {
            buffer.ensure_view(PREVIEW_VIEW);
        }
        let mut viewport = PreviewViewport::default();
        if let Content::Diff(diff) = &content {
            viewport.scroll = diff.initial_scroll();
        }
        if let Some(previous) = previous {
            if let (Content::Diff(previous_diff), Content::Diff(next)) =
                (&previous.content, &mut content)
            {
                viewport = previous.viewport;
                next.restore_from(previous_diff, &viewport);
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

    fn render<'a>(
        &mut self,
        area: PreviewArea,
        focused: bool,
        wrap: bool,
        config: Option<&'a StatusConfig>,
        loading: bool,
    ) -> (Vec<FrameRow>, Option<(&'a str, StatusContext)>) {
        self.area = Some(area);
        self.cursor = None;
        self.text_body = None;
        if area.width == 0 || area.height == 0 {
            self.viewport.hit_positions.clear();
            return (Vec::new(), None);
        }
        let kind = self.content.view_kind();
        let options = config.and_then(|config| config.view_options.get(kind));
        let status_name = statusline_name(options);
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
        let body = PreviewArea {
            y: area.y + rows.len(),
            height: self.viewport.height,
            ..area
        };
        let text_options = config.and_then(|config| config.view_options.get("text"));
        self.render_content(&mut rows, body, focused, wrap, options, text_options);
        rows.resize_with(area.height - status_height, FrameRow::default);
        let status = (status_height > 0).then(|| {
            let (mode, content) = self.content.status();
            (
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
            )
        });
        (rows, status)
    }

    fn apply_text_render(&mut self, body: PreviewArea, render: RenderResult) -> Vec<FrameRow> {
        self.text_body = Some(body);
        self.viewport.scroll = render.scroll;
        self.viewport.hit_positions = render.hit_positions;
        self.cursor = render.cursor.and_then(|(x, y)| {
            Some((
                u16::try_from(body.x + usize::from(x)).ok()?,
                u16::try_from(body.y + usize::from(y)).ok()?,
            ))
        });
        render.rows
    }

    fn render_content(
        &mut self,
        rows: &mut Vec<FrameRow>,
        area: PreviewArea,
        focused: bool,
        wrap: bool,
        options: Option<&Value>,
        text_options: Option<&Value>,
    ) {
        let height = area.height;
        match &mut self.content {
            Content::Text { buffer, .. } => {
                if self.interactive {
                    let gutter =
                        gutter_width(options, buffer.line_count().to_string().len(), area.width);
                    let body = PreviewArea {
                        x: area.x + gutter,
                        width: area.width - gutter,
                        ..area
                    };
                    let render = buffer.render(PREVIEW_VIEW, body.width, body.height, focused);
                    let view = buffer.view(PREVIEW_VIEW);
                    let line = view.cursor().0;
                    let numbers = LineNumbers::new(text_options, view.mode(), focused, line);
                    self.viewport.horizontal_scroll = view.horizontal_scroll();
                    let scroll = render.scroll;
                    let text_rows = self.apply_text_render(body, render);
                    for (i, mut row) in text_rows.into_iter().enumerate() {
                        let source = scroll + i;
                        if gutter > 0 {
                            row.spans.insert(
                                0,
                                span(
                                    line_number_text(numbers.number(source), gutter),
                                    if focused && line == source {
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
            Content::Diff(diff) => {
                let text = if self.interactive {
                    diff.render_text(area, &mut self.viewport, focused, options, text_options)
                } else {
                    None
                };
                if let Some((body, render)) = text {
                    rows.extend(self.apply_text_render(body, render));
                } else {
                    rows.extend(diff.render(
                        &mut self.viewport,
                        focused,
                        self.interactive,
                        options,
                    ));
                }
            }
        }
    }
}

#[derive(Clone)]
enum PreviewPublication {
    Ready,
    Pending,
    Stale { expires_at: Instant },
}

impl PreviewPublication {
    fn expired(&self, statuslines: &mut Statuslines) -> bool {
        let Self::Stale { expires_at } = self else {
            return false;
        };
        if statuslines.frame_time() >= *expires_at {
            return true;
        }
        statuslines.wake_at(*expires_at);
        false
    }
}

pub(super) struct Previews {
    panes: Vec<Pane>,
    layout: PreviewLayout,
    pub(super) diff_layout: Layout,
    area: Option<PreviewArea>,
    active: usize,
    focused: bool,
    dragging: Option<String>,
    publication: PreviewPublication,
}

impl Default for Previews {
    fn default() -> Self {
        Self {
            panes: Vec::new(),
            layout: PreviewLayout::Rows,
            diff_layout: Layout::default(),
            area: None,
            active: 0,
            focused: false,
            dragging: None,
            publication: PreviewPublication::Ready,
        }
    }
}

impl Previews {
    fn show_group_loading(&self, statuslines: &mut Statuslines, subscription: u64) -> bool {
        let pending = !matches!(self.publication, PreviewPublication::Ready)
            || self.panes.iter().any(|pane| pane.loading);
        statuslines.show_loading(
            &Target::PreviewGroup(subscription),
            pending.then_some(LoadingScope::Preview),
        )
    }

    pub(super) fn split(&self) -> anyhow::Result<Self> {
        Ok(Self {
            panes: self
                .panes
                .iter()
                .map(Pane::split)
                .collect::<anyhow::Result<_>>()?,
            layout: self.layout,
            diff_layout: self.diff_layout,
            area: None,
            active: self.active,
            focused: self.focused,
            publication: self.publication.clone(),
            dragging: None,
        })
    }

    pub(super) fn focused_slot(&self) -> Option<&str> {
        self.focused
            .then(|| self.panes.get(self.active))?
            .map(|pane| pane.id.as_str())
    }

    pub(super) fn has_git_diff(&self) -> bool {
        self.panes
            .iter()
            .any(|pane| matches!(&pane.content, Content::Diff(diff) if diff.text.is_some()))
    }

    pub(super) fn focus_diff_side(&mut self, side: SectionSource) -> bool {
        if !self.has_interactive_focus() {
            return false;
        }
        if let Some((preview, _)) = self.diff_view()
            && let Some(text) = &mut preview.text
            && text.focus_side(side)
        {
            preview.selection = preview.patch_selection_at_cursor();
            preview.follow_selection = true;
            true
        } else {
            false
        }
    }

    const fn has_interactive_focus(&self) -> bool {
        self.focused && !self.retains_stale_content()
    }

    pub(super) fn interaction_slot(&self) -> Option<&str> {
        self.focused_slot().filter(|_| self.has_interactive_focus())
    }

    pub(super) fn diff_search_kind(&self) -> Option<TextPromptKind> {
        if self.has_interactive_focus()
            && let Content::Diff(diff) = &self.panes.get(self.active)?.content
        {
            return diff.search_kind();
        }
        None
    }

    pub(super) fn event_selection(&self) -> Option<zess_protocol::editor_events::EditorSelection> {
        use zess_protocol::editor_events::EditorSelection;
        let pane = self
            .panes
            .get(self.active)
            .filter(|_| self.has_interactive_focus())?;
        Some(match &pane.content {
            Content::Text { buffer, .. } => EditorSelection::Text {
                cursors: buffer.selections(PREVIEW_VIEW),
            },
            Content::Diff(preview) => preview.event_selection(),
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

    pub(super) fn scope(&self) -> Option<&str> {
        if !self.has_interactive_focus() {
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
        if !self.has_interactive_focus() {
            return None;
        }
        self.panes.get(self.active).map(|pane| pane.content.scope())
    }

    pub(super) fn mode(&self) -> Option<&str> {
        if !self.has_interactive_focus() {
            return None;
        }
        match &self.panes.get(self.active)?.content {
            Content::Text { buffer, .. } => Some(buffer.view(PREVIEW_VIEW).mode()),
            Content::Diff(diff) => diff.text.as_ref().map_or(Some("normal"), |text| {
                Some(text.buffer().view(PREVIEW_VIEW).mode())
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
            match &mut pane.content {
                Content::Text { buffer, .. } => changed |= buffer.poll_syntax(),
                Content::Diff(diff) => {
                    if let Some(text) = &mut diff.text {
                        changed |= text.poll_syntax();
                    }
                }
                Content::Rows { .. } => {}
            }
        }
        changed
    }

    pub(super) fn text_view(&mut self) -> Option<(&mut TextBuffer, u64)> {
        if !self.has_interactive_focus() {
            return None;
        }
        let buffer = self.panes.get_mut(self.active)?.content.text_buffer()?;
        Some((buffer, PREVIEW_VIEW))
    }

    fn retain_patch_selection(&mut self) {
        if let Some(pane) = self.panes.get_mut(self.active)
            && let Content::Diff(diff) = &mut pane.content
            && let Some(text) = &mut diff.text
        {
            text.retain_patch_selection();
        }
    }

    pub(super) fn text_command(
        &mut self,
        command: TextCommand,
        count: usize,
        registers: zess_text::Registers,
    ) -> Option<anyhow::Result<TextEffect>> {
        if !self.has_interactive_focus() {
            return None;
        }
        let pane = self.panes.get_mut(self.active)?;
        let text = pane.content.text_buffer()?;
        if count > 1 {
            for digit in count.to_string().bytes() {
                text.push_command_count(PREVIEW_VIEW, digit - b'0');
            }
        }
        match &mut pane.content {
            Content::Diff(diff) => Some(diff.text.as_mut()?.execute(
                command,
                pane.viewport.height,
                registers,
            )),
            Content::Text { buffer, .. } => Some(buffer.execute(PREVIEW_VIEW, command)),
            Content::Rows { .. } => None,
        }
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

    pub(super) fn history_preview_jump(&self) -> Option<Box<HistoryPreviewJump>> {
        let pane = self.panes.get(self.active)?;
        let content = match &pane.content {
            Content::Diff(diff) => {
                let zess_git::DiffSource::Commit { commit } = diff.diff.source.as_ref()? else {
                    return None;
                };
                HistoryContent::Diff {
                    commit: commit.clone(),
                    patch: diff.text.as_ref().map(|text| text.jump(&diff.diff)),
                    selection: diff.patch_selection_at_cursor(),
                }
            }
            Content::Rows {
                rows,
                items: Some(items),
                ..
            } => HistoryContent::Items {
                primary: SummaryRow::capture(rows, items.primary)?,
                anchor: SummaryRow::capture(rows, items.anchor)?,
                selecting: items.selecting,
            },
            _ => return None,
        };
        Some(Box::new(HistoryPreviewJump {
            path: pane.path.clone(),
            content,
        }))
    }

    pub(super) fn restore_history_preview(
        &mut self,
        position: &PreviewPosition,
        jump: &HistoryPreviewJump,
    ) -> JumpRestore {
        if !matches!(self.publication, PreviewPublication::Ready) {
            return JumpRestore::Waiting;
        }
        // A finished summary with no file IDs means the file list failed or was
        // empty. A normal summary can still precede the requested diff.
        if let HistoryContent::Diff { commit, .. } = &jump.content
            && self.panes.iter().any(|pane| {
                !pane.loading
                    && pane.path == *commit
                    && matches!(&pane.content, Content::Rows { rows, items: Some(_), .. }
                    if rows.iter().all(|row| row.id.is_empty()))
            })
        {
            return JumpRestore::Unavailable;
        }
        let Some(pane) = self.panes.iter_mut().find(|pane| {
            pane.id == position.slot && pane.path == jump.path && pane.interactive && !pane.loading
        }) else {
            return JumpRestore::Waiting;
        };
        match (&jump.content, &mut pane.content) {
            (
                HistoryContent::Diff {
                    commit,
                    patch,
                    selection,
                },
                Content::Diff(diff),
            ) => {
                if !matches!(&diff.diff.source, Some(zess_git::DiffSource::Commit { commit: published }) if published == commit)
                {
                    return JumpRestore::Waiting;
                }
                if let Some(patch) = patch {
                    let Some(text) = &mut diff.text else {
                        return JumpRestore::Unavailable;
                    };
                    if !text.restore_jump(&diff.diff, patch) {
                        return JumpRestore::Unavailable;
                    }
                    diff.follow_selection = true;
                }
                diff.selection.clone_from(selection);
            }
            (
                HistoryContent::Items {
                    primary,
                    anchor,
                    selecting,
                },
                Content::Rows {
                    rows,
                    items: Some(items),
                    ..
                },
            ) => {
                let (Some(primary), Some(anchor)) = (primary.resolve(rows), anchor.resolve(rows))
                else {
                    return JumpRestore::Unavailable;
                };
                *items = Items {
                    primary,
                    anchor,
                    selecting: *selecting,
                };
            }
            _ => return JumpRestore::Unavailable,
        }
        if self.restore(position) {
            JumpRestore::Restored
        } else {
            JumpRestore::Unavailable
        }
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
            diff.deactivate();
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
            diff.activate(&pane.viewport);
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
        let diff_row = match &pane.content {
            Content::Diff(diff) => diff.hit_row(area, x, row),
            _ => None,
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
        let position = pane
            .text_body
            .filter(|body| body.contains(x, y))
            .and_then(|body| pane.viewport.hit_positions.get(y - body.y)?.get(x - body.x))
            .copied();
        let selected = match &mut pane.content {
            Content::Text { buffer, .. } => {
                if let Some(position) = position {
                    buffer.select_at(PREVIEW_VIEW, position, extend);
                }
                position.is_some()
            }
            Content::Diff(diff) => diff.select_at(diff_row, position, extend),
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
            .map(|pane| Pane::new(pane, &mut old))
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

    pub(super) fn configure(&mut self, header: &str, key_scope: Option<&str>) {
        for pane in &mut self.panes {
            header.clone_into(&mut pane.header);
            if pane.interactive {
                match (&mut pane.key_scope, key_scope) {
                    (Some(current), Some(scope)) => scope.clone_into(current),
                    (current, scope) => *current = scope.map(str::to_owned),
                }
            }
        }
    }

    pub(super) fn pending(&mut self) {
        if matches!(self.publication, PreviewPublication::Ready) {
            self.publication = PreviewPublication::Pending;
        }
    }

    pub(super) fn await_selection(&mut self, same_item: bool, now: Instant) {
        if !same_item
            && !self.panes.is_empty()
            && matches!(self.publication, PreviewPublication::Pending)
        {
            self.publication = PreviewPublication::Stale {
                expires_at: now + STALE_GIT_PREVIEW_GRACE,
            };
        }
    }

    pub(super) const fn retains_stale_content(&self) -> bool {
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
                &mut Vec::new(),
            ));
        }
    }

    pub(super) fn focused_diff(&self) -> bool {
        self.focused
            && self
                .panes
                .get(self.active)
                .is_some_and(|pane| matches!(pane.content, Content::Diff(_)))
    }

    pub(super) fn command(&mut self, name: &str, count: usize) -> bool {
        if self.retains_stale_content() && name != "preview.return" {
            return false;
        }
        let count = count.clamp(1, isize::MAX.unsigned_abs());
        match name {
            "preview.focus" => self.focus(),
            "preview.return" => self.leave(),
            _ if let Some(direction) = preview_scroll_direction(name) => {
                let step =
                    isize::try_from(count).expect("the preview count is clamped to isize::MAX");
                let (horizontal, vertical) = match direction {
                    Direction::Left => (-step, 0),
                    Direction::Right => (step, 0),
                    Direction::Up => (0, -step),
                    Direction::Down => (0, step),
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
                    Content::Diff(diff) => {
                        let Some(command) = DiffSelectionCommand::parse(name) else {
                            return false;
                        };
                        diff.selection_command(command, count, pane.viewport.height);
                        true
                    }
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

fn render_pending_preview(
    frame: &mut Frame,
    area: PreviewArea,
    preview: &Pane,
    config: Option<&StatusConfig>,
    loading: bool,
) {
    let mut rows = Vec::new();
    let options = config.and_then(|config| config.view_options.get(preview.content.view_kind()));
    if !preview.header.is_empty() {
        rows.push(row(fit(&preview.header, area.width), header_style(options)));
    }
    if loading {
        let text = loading_text(config, options);
        if !text.is_empty() {
            rows.push(row(fit(text, area.width), "comment"));
        }
    }
    rows.resize_with(area.height, FrameRow::default);
    put_rows(frame, area, rows);
}

impl Page {
    fn view_options<'a>(&'a self, config: Option<&'a StatusConfig>) -> &'a Value {
        if self.identity.is_none() {
            config
                .and_then(|config| config.view_options.get(self.position.source.kind.as_str()))
                .unwrap_or(&self.options)
        } else {
            &self.options
        }
    }

    fn render_items(
        &self,
        frame: &mut Frame,
        main: PreviewArea,
        config: Option<&StatusConfig>,
        statuslines: &mut Statuslines,
        focused: bool,
    ) {
        if main.width == 0 || main.height == 0 {
            return;
        }
        let display = &self.display;
        let position = &self.position;
        let options = self.view_options(config);
        let selection = &position.selection;
        let item_area = self.item_rows(frame.height);
        let filter_indicator = self.filter_pending().then_some("Filtering…");
        let inset = display.right_inset.min(main.width.saturating_sub(1));
        let width = main.width - inset;
        let mut rows = Vec::new();
        let status = !statusline_name(Some(options)).is_empty();
        let mut labels: Vec<_> = display.tabs.iter().map(tab_label).collect();
        if let Some(indicator) = filter_indicator
            && !status
        {
            labels.insert(0, indicator.into());
        }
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
        let selected = if self.previews.focused {
            &[][..]
        } else {
            &selection.selected
        };
        let jump = self.jump.as_ref();
        rows.extend(item_rows_with_labels(
            &display.rows,
            &self.columns,
            &viewport,
            selected,
            jump,
            |row| {
                if let super::PageRows::Git(files) = &self.rows
                    && frame.styles.contains_key("ui.sidebar.directory")
                    && files.tree.is_sidebar_directory(&row.id)
                {
                    Some("ui.sidebar.directory")
                } else {
                    None
                }
            },
        ));
        rows.resize_with(main.height - usize::from(status), FrameRow::default);
        if status {
            rows.push(self.render_item_status(
                main.width,
                inset,
                config,
                statuslines,
                options,
                focused,
            ));
        }
        put_rows(frame, main, rows);
    }

    fn render_item_status(
        &self,
        width: usize,
        inset: usize,
        config: Option<&StatusConfig>,
        statuslines: &mut Statuslines,
        options: &Value,
        focused: bool,
    ) -> FrameRow {
        let position = &self.position;
        let selection = &position.selection;
        let kind = position.source.kind.as_str();
        let local_outline = self.has_local_outline();
        let generation = self.generation();
        let filter_indicator = self.filter_pending().then_some("Filtering…");
        let git = &self.display.status["git"];
        let writing = self.display.loading
            && (git["write_command"].is_string() || git["write_epoch"].is_u64());
        let pending = if writing {
            None
        } else if self.identity.is_none() && !local_outline {
            Some(LoadingScope::View(generation))
        } else if self.display.loading {
            Some(
                git["query_id"]
                    .as_u64()
                    .map_or(LoadingScope::View(generation), |query| {
                        LoadingScope::GitQuery { generation, query }
                    }),
            )
        } else {
            None
        };
        let status_target = self
            .subscription_id()
            .map(Target::Page)
            .or_else(|| local_outline.then_some(Target::LocalPage(position.page_id)));
        let loading = status_target
            .as_ref()
            .map_or(self.display.loading, |target| {
                statuslines.show_loading(target, pending) || writing
            });
        let active = focused && !self.previews.focused;
        let title = if self.display.title.is_empty() {
            kind
        } else {
            &self.display.title
        };
        let status_identity = self
            .identity
            .as_ref()
            .map(|identity| (identity.view_id, identity.buffer_id))
            .or_else(|| {
                let buffer = position.source_buffer?;
                local_outline.then_some((position.page_id.sequence, buffer))
            });
        let mut spans = if let (Some((view_id, buffer_id)), Some(status_target), Some(config)) =
            (status_identity, status_target, config)
        {
            let context = StatusContext {
                kind: kind.into(),
                title: title.into(),
                active,
                modified: self.modified(),
                loading,
                view_id,
                buffer_id,
                width,
                right_inset: inset,
                mode: Some(
                    self.transport
                        .identities
                        .mode_name(position.mode)
                        .to_string(),
                ),
                options: options.clone(),
                plugin_status: self.display.status.clone(),
                plugin_status_data: self.display.status_data.clone(),
                content: StatusContent::Items {
                    selection_count: selection.selected.len(),
                    primary: selection.primary.clone(),
                    item_count: self.item_count,
                },
            };
            statuslines.render(
                status_target,
                Some(config),
                statusline_name(Some(options)),
                context,
                None,
            )
        } else {
            Vec::new()
        };
        if let Some(indicator) = filter_indicator {
            let style = if active { "status" } else { "status.inactive" };
            spans = vec![span(fit(indicator, width), style)];
        } else if spans.is_empty() {
            let style = if active { "status" } else { "status.inactive" };
            let indicator = if loading && (self.identity.is_none() || config.is_none()) {
                loading_text(config, Some(options))
            } else {
                ""
            };
            spans.push(span(fit(&format!(" {title}{indicator}"), width), style));
        }
        FrameRow { spans }
    }

    fn render_previews(
        &mut self,
        frame: &mut Frame,
        preview_area: Option<PreviewArea>,
        config: Option<&StatusConfig>,
        statuslines: &mut Statuslines,
        focused: bool,
    ) {
        self.previews.area = preview_area;
        let (Some(area), Some(subscription)) = (preview_area, self.subscription_id()) else {
            return;
        };
        let git_preview = self.is_git();
        let generation = self.generation();
        let wrap = self.position.source.kind.as_str() == "files"
            && self
                .view_options(config)
                .get("preview-wrap")
                .and_then(Value::as_bool)
                .unwrap_or(true);
        let previews = &mut self.previews;
        let expired = previews.publication.expired(statuslines);
        let group_loading =
            git_preview.then(|| previews.show_group_loading(statuslines, subscription));
        let areas = previews.layout.rectangles(area, previews.panes.len());
        for (index, (preview, area)) in previews.panes.iter_mut().zip(areas).enumerate() {
            let loading = group_loading.map(|loading| loading && index == 0);
            if expired {
                render_pending_preview(frame, area, preview, config, loading == Some(true));
                continue;
            }

            let focused = focused && previews.focused && previews.active == index;
            let status_target = Target::Preview {
                subscription,
                slot: preview.id.clone(),
            };
            let loading = loading.unwrap_or_else(|| {
                area.width != 0
                    && area.height != 0
                    && statuslines.show_loading(
                        &status_target,
                        preview.loading.then_some(LoadingScope::View(generation)),
                    )
            });
            if let Content::Diff(diff) = &mut preview.content {
                let options = config.and_then(|config| config.view_options.get("diff"));
                diff.set_layout(previews.diff_layout, area, options);
            }
            let (mut rows, status) = preview.render(area, focused, wrap, config, loading);
            if let Some((name, context)) = status {
                rows.push(FrameRow {
                    spans: statuslines.render(status_target, config, name, context, None),
                });
            }
            if focused && preview.cursor.is_some() {
                frame.cursor = preview.cursor;
            }
            put_rows(frame, area, rows);
        }
    }
}

pub(super) fn render(
    frame: &mut Frame,
    page: &mut Page,
    config: Option<&StatusConfig>,
    statuslines: &mut Statuslines,
    focused: bool,
) {
    let available = PreviewArea {
        x: 0,
        y: 0,
        width: frame.width.into(),
        height: usize::from(frame.height.saturating_sub(1)),
    };
    frame.rows = vec![FrameRow::default(); available.height];
    frame.cursor = None;
    let (main, preview) = if page.previews.panes.is_empty() {
        (available, None)
    } else {
        let (main, preview) = available.split_preview();
        (main, Some(preview))
    };
    page.render_items(frame, main, config, statuslines, focused);
    page.render_previews(frame, preview, config, statuslines, focused);
}
