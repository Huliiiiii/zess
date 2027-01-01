use std::borrow::Cow;
use std::time::Instant;

use crate::documents::select_with_mouse;
use crate::presentation::{
    ChangedLineStyle, LineNumbers, gutter_width, header_style, line_number_text,
};
use crate::statusline::{Target, loading_text};
use anyhow::Result;
use serde_json::Value;
use zess_platform::display_absolute_path;
use zess_plugin::{
    PreviewArea, StatusConfig, StatusContent, StatusContext, command_menu::render_key_hints,
};
use zess_protocol::{
    BufferKind, BufferSummary, SessionSnapshot, ViewSnapshot, workspace_view::DocumentPane,
};
use zess_text::{TextEffect, TextObjectPrompt};
use zess_ui::{
    CursorShape, Frame, FrameRow, MouseEvent, MouseKind, Span, clip_spans, fit, spans_width,
};

use super::{BASELINE_VIEW, Effect, PaneSurface, Workbench, layer};

struct Region {
    document: DocumentPane,
    pane: PreviewArea,
    body: PreviewArea,
    positions: Vec<Vec<usize>>,
    double_click_command: Option<String>,
}

#[derive(Default)]
pub(super) struct DocumentHits {
    regions: Vec<Region>,
    pub(super) drag: Option<DocumentPane>,
}

pub(super) fn span(text: impl Into<String>, style: &str) -> Span {
    Span {
        text: text.into(),
        style: style.into(),
        base_style: None,
    }
}

pub(super) fn relative_title<'a>(title: &'a str, workspace: &str) -> Option<&'a str> {
    let workspace = workspace.trim_end_matches(['/', '\\']);
    title
        .strip_prefix(workspace)
        .and_then(|suffix| suffix.strip_prefix(['/', '\\']))
}

pub(super) fn add_rows(frame: &mut Frame, area: PreviewArea, rows: Vec<FrameRow>) {
    for (index, row) in rows.into_iter().enumerate().take(area.height) {
        let Some(out) = frame.rows.get_mut(area.y + index) else {
            break;
        };
        let used = spans_width(&out.spans);
        if area.x > used {
            let padding = area.x - used - 1;
            let mut text = String::with_capacity(padding + '│'.len_utf8());
            text.extend(std::iter::repeat_n(' ', padding));
            text.push('│');
            out.spans.push(span(text, "window"));
        }
        out.spans.extend(clip_spans(row.spans, area.width));
    }
}

pub(super) fn add_subframe(frame: &mut Frame, area: PreviewArea, part: Frame, focused: bool) {
    frame.styles = part.styles;
    if focused {
        frame.cursor = part.cursor.and_then(|(x, y)| {
            Some((
                u16::try_from(usize::from(x) + area.x).ok()?,
                u16::try_from(usize::from(y) + area.y).ok()?,
            ))
        });
        frame.cursor_shape = part.cursor_shape;
        frame.prompt = part.prompt;
    }
    add_rows(frame, area, part.rows);
}

pub(super) fn document_title<'a>(
    state: &'a SessionSnapshot,
    view: Option<&'a ViewSnapshot>,
    buffer: Option<&'a BufferSummary>,
) -> Cow<'a, str> {
    view.map(|view| view.title.as_str())
        .filter(|s| !s.is_empty())
        .map(|title| Cow::Borrowed(relative_title(title, &state.workspace_root).unwrap_or(title)))
        .or_else(|| match &buffer?.kind {
            BufferKind::Draft { key } => Some(Cow::Borrowed(key)),
            BufferKind::Text { path: Some(path) } => Some(
                relative_title(path, &state.workspace_root)
                    .map_or_else(|| display_absolute_path(path), Cow::Borrowed),
            ),
            BufferKind::Snapshot {
                title: Some(title), ..
            } => Some(Cow::Borrowed(title)),
            _ => None,
        })
        .unwrap_or(Cow::Borrowed("[scratch]"))
}

pub(crate) fn text_view_options<'a>(
    state: &'a SessionSnapshot,
    pane: DocumentPane,
    config: Option<&'a StatusConfig>,
) -> (Option<&'a ViewSnapshot>, &'a str, &'a Value) {
    let view = state
        .views
        .iter()
        .find(|v| v.buffer_id == pane.buffer_id && v.view_id == pane.view_id)
        .or_else(|| state.views.iter().find(|v| v.buffer_id == pane.buffer_id));
    let kind = view.map_or("text", |view| view.kind.as_str());
    let options = view
        .and_then(|view| view.options.as_ref())
        .or_else(|| config.and_then(|config| config.view_options.get(kind)))
        .unwrap_or(&state.text_options);
    (view, kind, options)
}

impl Workbench {
    pub(super) fn toggle_inlay_hints(&mut self, pane: DocumentPane, state: &SessionSnapshot) {
        let config = self.editor.catalog().map(|catalog| &catalog.status);
        let (_, kind, options) = text_view_options(state, pane, config);
        self.documents.toggle_inlay_hints(
            pane.buffer_id,
            zess_plugin::text_inlay_hints(kind, Some(options)),
        );
    }

    fn pending_text_object(&mut self, state: &SessionSnapshot) -> Option<TextObjectPrompt> {
        if let Some(draft) = self.active_draft() {
            return draft.text.pending_text_object(layer::VIEW);
        }
        if let Some((text, _)) = self.active_git_baseline() {
            return text.pending_text_object(BASELINE_VIEW);
        }
        if let Some(pane) = self.active_document(state) {
            return self
                .documents
                .text(pane.buffer_id)?
                .pending_text_object(pane.view_id);
        }
        if self.git_sidebar_focused() {
            return None;
        }

        let (text, view) = self.pages.preview_text()?;
        text.pending_text_object(view)
    }

    fn document_status_content(&self, document: DocumentPane, deleted: bool) -> StatusContent {
        let DocumentPane { buffer_id, view_id } = document;
        let Some(position) = self.documents.position(buffer_id, view_id) else {
            return StatusContent::None;
        };
        let selection_count = self
            .documents
            .selection_count(buffer_id, view_id)
            .unwrap_or(1);
        StatusContent::text(position, selection_count, deleted)
    }

    fn render_excerpts(
        &mut self,
        state: &SessionSnapshot,
        frame: &mut Frame,
        area: PreviewArea,
        id: u64,
        focused: bool,
    ) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let edits = self
            .stack
            .excerpts
            .get_mut(&id)
            .expect("the visible excerpt layer has a view");
        if edits.is_empty() {
            add_rows(
                frame,
                area,
                vec![FrameRow {
                    spans: vec![span(fit(edits.title(), area.width), "comment")],
                }],
            );
            return;
        }
        let pane = edits.active_document();
        let DocumentPane { view_id, buffer_id } = pane;
        let config = self.editor.catalog().map(|catalog| &catalog.status);
        let (_, kind, options) = text_view_options(state, pane, config);
        let status = options
            .get("statusline")
            .and_then(Value::as_str)
            .unwrap_or("default");
        let height = area.height - usize::from(!status.is_empty() && area.height > 1);
        let caret = focused && !self.editor.help_focused() && !self.editor.prompt_active();
        edits.render(
            frame,
            PreviewArea { height, ..area },
            &mut self.documents,
            caret,
            state,
            (config, &mut self.statuslines),
        );
        let mode = self.documents.mode(buffer_id, view_id).unwrap_or("normal");
        if caret
            && edits.ready()
            && let Some(text) = self.documents.text(buffer_id)
        {
            frame.cursor_shape = CursorShape::for_mode(mode);
            frame.prompt = text.pending_input(view_id);
        }
        if height == area.height {
            return;
        }
        let title = edits.title().to_owned();
        let document_status = if edits.ready() {
            let deleted = state
                .buffers
                .iter()
                .any(|buffer| buffer.id == buffer_id && buffer.deleted);
            self.document_status_content(pane, deleted)
        } else {
            StatusContent::None
        };
        let context = StatusContext {
            kind: kind.into(),
            title,
            view_id,
            buffer_id,
            active: focused && !self.editor.help_focused(),
            modified: self.documents.is_modified(buffer_id, state),
            mode: Some(mode.into()),
            options: options.clone(),
            width: area.width,
            content: document_status,
            ..Default::default()
        };
        let spans =
            self.statuslines
                .render(Target::Document(view_id), config, status, context, None);
        add_rows(
            frame,
            PreviewArea {
                y: area.y + height,
                height: 1,
                ..area
            },
            vec![FrameRow { spans }],
        );
    }

    fn manager_options(config: Option<&StatusConfig>) -> (Option<&Value>, &str) {
        let options = config.and_then(|config| config.view_options.get("stack-manager"));
        let status = options
            .and_then(|options| options.get("statusline"))
            .and_then(Value::as_str)
            .unwrap_or("default");
        (options, status)
    }

    pub(super) fn layout_manager(&mut self, host: u64, height: usize) {
        if let Some((manager, layers)) = self.stack.manager_rows(host) {
            let config = self.editor.catalog().map(|catalog| &catalog.status);
            let (_, status) = Self::manager_options(config);
            let height = height - usize::from(height > 1 && !status.is_empty());
            manager.layout(layers, height);
        }
    }

    fn render_stack_manager(
        &mut self,
        state: &SessionSnapshot,
        frame: &mut Frame,
        area: PreviewArea,
        pane: DocumentPane,
        focused: bool,
    ) {
        if area.width == 0 || area.height == 0 {
            return;
        }

        let config = self.editor.catalog().map(|catalog| &catalog.status);
        let (options, status_name) = Self::manager_options(config);
        let status = !status_name.is_empty() && area.height > 1;
        let height = area.height - usize::from(status);
        let mut rows;
        let mut content = StatusContent::None;
        let mut mode = "normal";
        if let Some(manager) = self.stack_manager(pane.view_id)
            && let Some(items) = self.stack_rows(manager.position.target, state)
        {
            let caret = focused && !self.editor.prompt_active() && !self.editor.help_focused();
            let item_count = items.len();
            rows = manager.render(items, frame, PreviewArea { height, ..area }, focused, caret);
            let position = &manager.position;
            if position.selecting {
                mode = "select";
            }
            content = StatusContent::Items {
                selection_count: position.selection.selected.len(),
                primary: position.selection.primary.clone(),
                item_count,
            };
        } else {
            rows = vec![FrameRow {
                spans: vec![span("Target stack closed", "comment")],
            }];
        }
        rows.resize_with(height, FrameRow::default);
        if status {
            let status_context = StatusContext {
                kind: "stack-manager".into(),
                title: "Stack Manager".into(),
                view_id: pane.view_id,
                buffer_id: pane.buffer_id,
                width: area.width,
                active: focused && !self.editor.help_focused(),
                mode: Some(mode.into()),
                options: options.cloned().unwrap_or_default(),
                content,
                ..Default::default()
            };
            let spans = if config.is_some() {
                self.statuslines.render(
                    Target::Manager(pane.view_id),
                    config,
                    status_name,
                    status_context,
                    None,
                )
            } else {
                vec![span(
                    fit(" Stack Manager", area.width),
                    if status_context.active {
                        "status"
                    } else {
                        "status.inactive"
                    },
                )]
            };
            rows.push(FrameRow { spans });
        }
        add_rows(frame, area, rows);
    }

    pub(crate) fn pending_fullscreen_document(
        &self,
        state: &SessionSnapshot,
    ) -> Option<DocumentPane> {
        let pane = self.fullscreen_pane()?;
        (self.statuslines.document_loading_deferred(pane)
            && !self.modal_input_active()
            && state.prompt.is_none())
        .then_some(pane)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "The document pane derives its gutter, pointer region, cursor, and statusline from the same rendered viewport and focus state."
    )]
    fn render_text(
        &mut self,
        state: &SessionSnapshot,
        frame: &mut Frame,
        area: PreviewArea,
        document: DocumentPane,
        focused: bool,
    ) {
        let DocumentPane { buffer_id, view_id } = document;
        if area.width == 0 || area.height == 0 {
            return;
        }
        let config = self.editor.catalog().map(|catalog| &catalog.status);
        let (view, kind, options) = text_view_options(state, document, config);
        let option = |name: &str| options.get(name);
        let status_name = option("statusline")
            .and_then(Value::as_str)
            .unwrap_or("default");
        let status = !status_name.is_empty();
        let status_target = Target::Document(view_id);
        let loading = self
            .statuslines
            .show_document_loading(document, self.documents.is_waiting_for_document(buffer_id));
        let header = view.map_or("", |v| v.header.as_str());
        let header_rows = usize::from(!header.is_empty() && area.height > usize::from(status));
        let height = area
            .height
            .saturating_sub(usize::from(status) + header_rows);
        let lines = self.documents.line_count(buffer_id).unwrap_or(1);
        let mark_width = usize::from(area.width >= 2 && self.git_gutter_reserved(document, state));
        let line_number_width = gutter_width(
            Some(options),
            lines.to_string().len(),
            area.width - mark_width,
        );
        let gutter = line_number_width + mark_width;
        let caret = focused && !self.editor.prompt_active() && !self.editor.help_focused();
        let mut rows = Vec::with_capacity(area.height);
        if header_rows > 0 {
            rows.push(FrameRow {
                spans: vec![span(fit(header, area.width), header_style(Some(options)))],
            });
        }
        let wrap_indicator = zess_plugin::text_wrap_indicator(kind, Some(options));
        let hint_version = if kind == "text"
            && height > 0
            && area.width > gutter
            && self.language_commands(document, state).inlay_hints
        {
            self.documents
                .prepare_inlay_hints(document, zess_plugin::text_inlay_hints(kind, Some(options)))
        } else {
            self.documents.clear_inlay_hints(|view, _| view == view_id);
            None
        };
        if let Some(mut render) =
            self.documents
                .render(document, area.width - gutter, height, caret, wrap_indicator)
        {
            if let Some(version) = hint_version {
                self.documents.request_inlay_hints(document, version);
            }
            let position = self
                .documents
                .position(buffer_id, view_id)
                .unwrap_or_default();
            let git_lines = self.file_gutter_lines(document, state);
            let numbers = LineNumbers::new(
                Some(options),
                self.documents.mode(buffer_id, view_id).unwrap_or("normal"),
                focused,
                position.0,
            );
            for (mut row, line) in render
                .rows
                .into_iter()
                .zip(render.source_lines)
                .take(height)
            {
                if line_number_width > 0 {
                    row.spans.insert(
                        0,
                        span(
                            line.map_or_else(
                                || " ".repeat(line_number_width),
                                |line| line_number_text(numbers.number(line), line_number_width),
                            ),
                            if focused && line == Some(position.0) {
                                "linenr.current"
                            } else {
                                "linenr"
                            },
                        ),
                    );
                }
                if mark_width > 0 {
                    let marker = line
                        .and_then(|line| {
                            let (changes, staged) = git_lines?;
                            changes.file_gutter_mark(lines, line, staged)
                        })
                        .map_or_else(|| span(" ", "linenr"), ChangedLineStyle::gutter);
                    row.spans.insert(0, marker);
                }
                rows.push(row);
            }
            self.hits.regions.push(Region {
                document,
                pane: area,
                body: PreviewArea {
                    x: area.x + gutter,
                    y: area.y + header_rows,
                    width: area.width - gutter,
                    height,
                },
                positions: std::mem::take(&mut render.hit_positions),
                double_click_command: option("double-click-command")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            });
            if caret {
                frame.cursor = render.cursor.map(|(x, y)| {
                    (
                        u16::try_from(usize::from(x) + area.x + gutter)
                            .expect("the editor cursor fits the terminal width"),
                        u16::try_from(usize::from(y) + area.y + header_rows)
                            .expect("the editor cursor fits the terminal height"),
                    )
                });
            }
        } else if loading && !status && height > 0 {
            let text = loading_text(config, Some(options));
            if !text.is_empty() {
                rows.push(FrameRow {
                    spans: vec![span(fit(text, area.width), "comment")],
                });
            }
        }
        rows.resize_with(area.height - usize::from(status), FrameRow::default);
        let mode = self.documents.mode(buffer_id, view_id).unwrap_or("normal");
        if status {
            let buffer = state.buffers.iter().find(|buffer| buffer.id == buffer_id);
            let context = StatusContext {
                kind: kind.to_owned(),
                title: document_title(state, view, buffer).into_owned(),
                view_id,
                buffer_id,
                active: focused && !self.editor.help_focused(),
                modified: self.documents.is_modified(buffer_id, state),
                loading,
                width: area.width,
                mode: Some(mode.into()),
                options: options.clone(),
                content: self
                    .document_status_content(document, buffer.is_some_and(|buffer| buffer.deleted)),
                ..Default::default()
            };
            let previous = view.and_then(|view| view.statusline.as_ref());
            let spans = if config.is_none() && previous.is_none() && loading {
                let text = loading_text(config, Some(options));
                if text.is_empty() {
                    Vec::new()
                } else {
                    vec![span(fit(text, area.width), "status")]
                }
            } else {
                self.statuslines
                    .render(status_target, config, status_name, context, previous)
            };
            rows.push(FrameRow { spans });
        }
        if focused {
            frame.cursor_shape = match mode {
                "insert" => CursorShape::Bar,
                "select" => CursorShape::Underline,
                _ => CursorShape::Block,
            };
            if let Some(text) = self.documents.text(buffer_id)
                && self.documents.mode(buffer_id, view_id).is_some()
            {
                frame.prompt = text.pending_input(view_id);
            }
        }
        add_rows(frame, area, rows);
    }

    pub(crate) fn prepare_frame(&mut self, state: &SessionSnapshot, width: u16, height: u16) {
        self.width = width;
        self.height = height;
        self.ensure_git_gutter(state);
        self.resize_pages(width, self.editor.source_height(height));
    }

    #[cfg(test)]
    pub(crate) fn render(
        &mut self,
        state: &SessionSnapshot,
        width: u16,
        height: u16,
    ) -> Result<Frame> {
        self.prepare_frame(state, width, height);
        self.frame(state)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "The frame composes local panes and server-rendered surfaces in layout order so the active pane determines page content and cursor ownership."
    )]
    pub(crate) fn frame(&mut self, state: &SessionSnapshot) -> Result<Frame> {
        let width = self.width;
        let height = self.height;
        let source_height = self.editor.source_height(height);
        self.hits.regions.clear();
        let (mut styles, blends) = if let Some(theme) = self.editor.theme_preview() {
            let styles = state
                .theme_style_context
                .styles(theme.palette.clone(), Some(&theme.overrides));
            (styles, &theme.terminal_blends)
        } else {
            (
                state.styles.clone(),
                &state.theme_style_context.terminal_blends,
            )
        };
        if let Some(background) = self.terminal_background {
            blends.apply(&mut styles, background);
        }
        let mut frame = Frame {
            width,
            height: source_height,
            styles,
            mouse_enabled: state.editor_options.mouse,
            status: state.status.message.clone(),
            ..Frame::default()
        };
        self.statuslines.begin_frame(Instant::now());
        let rectangles = self.pane_rectangles(width, source_height);
        let active = self.active_pane();
        let editor_area = self.editor_area(width, source_height);
        let sidebar_visible = editor_area.x > 0;
        if rectangles.is_empty() && !sidebar_visible {
            let config = self.editor.catalog().map(|catalog| &catalog.status);
            if !self
                .pages
                .render(&mut frame, config, &mut self.statuslines, true)
            {
                frame = super::host::render(
                    state,
                    width,
                    source_height,
                    config,
                    &mut self.statuslines,
                    frame.styles,
                )?;
            }
        } else if sidebar_visible
            || self.git_sidebar_focused()
            || rectangles.len() > 1
            || self.active_manager().is_some()
            || matches!(self.active_surface(), PaneSurface::Excerpts(_))
            || self.active_document(state).is_some()
            || self.active_git_comparison()
            || self.pages.scope().is_some()
        {
            frame.rows.resize_with(
                usize::from(source_height.saturating_sub(1)),
                FrameRow::default,
            );
            if sidebar_visible {
                self.render_host_git_sidebar(&mut frame);
            }
            if rectangles.is_empty() {
                let focused = !self.git_sidebar_focused();
                let mut part = Frame {
                    width: u16::try_from(editor_area.width)
                        .expect("the editor area fits the terminal width"),
                    height: source_height,
                    styles: std::mem::take(&mut frame.styles),
                    ..Frame::default()
                };
                if !self.pages.render(
                    &mut part,
                    self.editor.catalog().map(|catalog| &catalog.status),
                    &mut self.statuslines,
                    focused,
                ) {
                    part = super::host::render(
                        state,
                        part.width,
                        source_height,
                        self.editor.catalog().map(|catalog| &catalog.status),
                        &mut self.statuslines,
                        part.styles,
                    )?;
                }
                add_subframe(&mut frame, editor_area, part, focused);
            }
            for (pane, area) in rectangles {
                let active = active == Some(pane);
                let focused = active && !self.git_sidebar_focused();
                let caret = focused && !self.editor.prompt_active() && !self.editor.help_focused();
                let surface = self.pane_surface(pane.view_id);
                if !matches!(surface, PaneSurface::Document { .. }) {
                    self.documents
                        .clear_inlay_hints(|view, _| view == pane.view_id);
                }
                match surface {
                    PaneSurface::Hidden => {}
                    PaneSurface::GitSidebar => {
                        self.render_git_sidebar(&mut frame, area, pane.view_id);
                    }
                    PaneSurface::Manager(_) => {
                        self.render_stack_manager(state, &mut frame, area, pane, focused);
                    }
                    PaneSurface::Excerpts(id) => {
                        self.render_excerpts(state, &mut frame, area, id, focused);
                    }
                    PaneSurface::ProjectDiff => {
                        self.render_git_project(pane.view_id, &mut frame, area, caret, state);
                    }
                    PaneSurface::Comparison => {
                        self.render_git_comparison(pane, &mut frame, area, caret, state);
                    }
                    PaneSurface::EditorDocument(_)
                    | PaneSurface::Document { .. }
                    | PaneSurface::PendingComparison => {
                        self.render_text(state, &mut frame, area, pane, focused);
                    }
                    PaneSurface::Page => {
                        let pages = if active {
                            &mut self.pages
                        } else {
                            self.other_pages
                                .get_mut(&pane.view_id)
                                .expect("a visible page belongs to the pane")
                        };
                        let mut pane_frame = Frame {
                            width: u16::try_from(area.width)
                                .expect("the pane fits the terminal width"),
                            height: u16::try_from(area.height)
                                .expect("the pane fits the terminal height")
                                + 1,
                            styles: std::mem::take(&mut frame.styles),
                            ..Frame::default()
                        };
                        let config = self.editor.catalog().map(|catalog| &catalog.status);
                        pages.render(&mut pane_frame, config, &mut self.statuslines, focused);
                        add_subframe(&mut frame, area, pane_frame, focused);
                    }
                }
            }
        } else {
            frame = super::host::render(
                state,
                width,
                source_height,
                self.editor.catalog().map(|catalog| &catalog.status),
                &mut self.statuslines,
                frame.styles,
            )?;
        }
        self.statuslines.finish_frame();
        self.documents.clear_inlay_hints(|view, request| {
            !self.hits.regions.iter().any(|region| {
                region.document.view_id == view && region.document.buffer_id == request.buffer_id
            })
        });
        self.render_layer(&mut frame);
        if let Some(notice) = self.documents.closed_notice() {
            frame.status = notice;
        } else if self
            .active_document(state)
            .is_some_and(|pane| self.documents.is_reloading(pane.buffer_id))
        {
            frame.status = "Reload pending. Editing and saving are paused.".into();
        }
        frame.height = height;
        frame
            .rows
            .resize_with(usize::from(height.saturating_sub(1)), FrameRow::default);
        self.render_editor_overlay(state, &mut frame);
        Ok(frame)
    }

    fn render_editor_overlay(&mut self, state: &SessionSnapshot, frame: &mut Frame) {
        let confirmation = if let Some(question) = self.page_confirmation() {
            Some((question, self.editor.prompt_error()))
        } else {
            super::host::confirmation(state)
                .map(|prompt| (prompt.label.as_str(), prompt.error.as_deref()))
        };
        if let Some((question, warning)) = confirmation {
            frame.status = crate::confirmation::render_confirmation(
                frame,
                self.editor.confirmation_keys(),
                question,
                warning,
            );
            return;
        }
        if !self.editor.prompt_active() && !self.editor.help_focused() {
            if let Some(prompt) = self.pending_text_object(state) {
                if render_key_hints(
                    &mut frame.rows,
                    frame.width.into(),
                    prompt.title,
                    prompt.choices,
                ) {
                    frame.prompt.clear();
                    frame.cursor = None;
                } else {
                    frame.prompt =
                        format!("{} · {} to cancel", prompt.title, zess_ui::KeyLabel("Esc"));
                }
            }
            let count = self.command_count(state);
            if !count.is_empty() {
                frame.prompt = if frame.prompt.is_empty() {
                    count.to_string()
                } else {
                    format!("{count} · {}", frame.prompt)
                };
            }
        }
        let keys = self.key_context(state);
        self.editor
            .render(frame, &keys.context(self.command_buffer_kind(state)));
    }

    pub(super) fn mouse_text(
        &mut self,
        event: &MouseEvent,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<bool> {
        if !state.editor_options.mouse {
            return Ok(true);
        }
        if event.kind == MouseKind::Release {
            return Ok(self.hits.drag.take().is_some());
        }
        let (x, y) = (usize::from(event.column), usize::from(event.row));
        let Some(hit) = self.hits.regions.iter().find(|r| r.pane.contains(x, y)) else {
            return Ok(false);
        };
        let doc = hit.document;
        match event.kind {
            MouseKind::ScrollUp | MouseKind::ScrollDown => {
                self.hits.drag = None;
                let count =
                    isize::try_from(state.editor_options.scroll_lines).unwrap_or(isize::MAX);
                self.documents.edit(doc.buffer_id, doc.view_id, |text| {
                    text.scroll_view(
                        doc.view_id,
                        0,
                        if event.kind == MouseKind::ScrollUp {
                            -count
                        } else {
                            count
                        },
                    );
                    Ok(TextEffect::default())
                })?;
            }
            MouseKind::Press | MouseKind::DoubleClick | MouseKind::Drag => {
                let extend = event.kind == MouseKind::Drag;
                if extend && self.hits.drag != Some(doc) {
                    return Ok(true);
                }
                let position = hit
                    .body
                    .contains(x, y)
                    .then(|| {
                        hit.positions
                            .get(y - hit.body.y)
                            .and_then(|row| row.get(x - hit.body.x))
                            .copied()
                    })
                    .flatten();
                let command = if event.kind == MouseKind::DoubleClick && position.is_some() {
                    hit.double_click_command.clone()
                } else {
                    None
                };
                if !extend {
                    self.hits.drag = None;
                    self.focus_pane(doc.view_id);
                }
                if let Some(position) = position
                    && !self.documents.is_reloading(doc.buffer_id)
                {
                    self.documents.edit(doc.buffer_id, doc.view_id, |text| {
                        select_with_mouse(text, doc.view_id, position, extend)
                    })?;
                    if let Some(command) = command {
                        self.click_command(&command, state, effects)?;
                    } else {
                        self.hits.drag = Some(doc);
                    }
                }
            }
            MouseKind::Release => {}
        }
        Ok(true)
    }
}
