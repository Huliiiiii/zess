use std::collections::HashMap;

use anyhow::{Context, Result, bail, ensure};
use zess_plugin::{CONFIRMATION_KEY_SCOPE, ConfirmationAction, HostRequest, StatusConfig};
use zess_protocol::{
    CommandAction, CommandTarget, PromptSnapshot, SemanticRow, SessionSnapshot, SurfaceSnapshot,
    ViewContent, ViewSelection, ViewSnapshot,
};
use zess_text::PreviewViewport;
use zess_ui::{
    ColumnAlignment, CursorShape, DisplayCell, DisplayRow, Frame, FrameRow, RowColumns, Span,
    TextStyle, clip_spans, fit, skip_columns, spans_width,
};

use crate::pages::item_rows;
use crate::presentation::{DiffRowLayout, gutter_width, header_style};
use crate::statusline::{LoadingScope, Statuslines, Target, loading_text};

#[cfg(test)]
mod tests;
mod text;

use text::TextViewport;

pub(super) fn confirmation(state: &SessionSnapshot) -> Option<&PromptSnapshot> {
    let prompt = state.prompt.as_ref()?;
    let owner = super::host_view(state)?;
    (owner.view_id == prompt.owner_view
        && owner.buffer_id == prompt.owner_buffer
        && owner.key_scopes == [CONFIRMATION_KEY_SCOPE])
    .then_some(prompt)
}

pub(super) fn answer_confirmation(
    prompt: &PromptSnapshot,
    action: ConfirmationAction,
) -> super::Effect {
    let name = match action {
        ConfirmationAction::Confirm => "prompt.submit",
        ConfirmationAction::Cancel => "prompt.cancel",
    };
    super::Effect::Command(CommandAction::Request {
        target: CommandTarget::View {
            view_id: prompt.owner_view,
            buffer_id: prompt.owner_buffer,
        },
        request: HostRequest::Action {
            name: name.into(),
            argument: serde_json::Value::Null,
        },
    })
}

fn span(text: String, style: &str) -> Span {
    Span {
        text,
        style: style.to_owned(),
        base_style: None,
    }
}

fn row(text: String, style: &str) -> FrameRow {
    FrameRow {
        spans: vec![span(text, style)],
    }
}

fn selected_ids(selection: &ViewSelection, focused: bool) -> &[String] {
    match selection {
        ViewSelection::Items { ids, .. } if focused => ids,
        _ => &[],
    }
}

fn render_items(
    output: &mut Vec<FrameRow>,
    rows: &[SemanticRow],
    alignment: ColumnAlignment,
    viewport: &PreviewViewport,
    selected: &[String],
) {
    let display: Vec<_> = rows
        .iter()
        .map(|row| DisplayRow {
            id: row.id.clone(),
            text: row.text.clone(),
            matches: row.matches.clone(),
            highlight: row.highlight.clone(),
            prefix: row.prefix.clone(),
            style: row.style.clone(),
            depth: row.depth,
            cells: row
                .cells
                .iter()
                .map(|spans| DisplayCell {
                    spans: spans.clone(),
                })
                .collect(),
        })
        .collect();
    let columns = RowColumns::measure(&display, alignment);
    output.extend(item_rows(&display, &columns, viewport, selected, None));
}

fn diff_rows(
    rows: &[SemanticRow],
    view: &ViewSnapshot,
    viewport: &PreviewViewport,
    selected: &[String],
) -> impl Iterator<Item = FrameRow> {
    let rendered = rows.iter().any(|row| !row.cells.is_empty());
    let digits = (!rendered).then(|| {
        rows.iter()
            .filter_map(|row| row.line_number)
            .max()
            .unwrap_or_default()
            .to_string()
            .len()
    });
    let layout = DiffRowLayout::new(viewport.width, view.options.as_ref(), digits);
    rows.iter()
        .skip(viewport.scroll)
        .take(viewport.height)
        .map(move |source| {
            let spans = source
                .cells
                .first()
                .cloned()
                .unwrap_or_else(|| vec![span(source.text.clone(), &source.style)]);
            layout.render(
                spans,
                &source.style,
                source.line_number,
                None,
                viewport.horizontal_scroll,
                selected.contains(&source.id),
            )
        })
}

type PaneRows = (Vec<FrameRow>, Option<(u16, u16)>);

fn render_view(
    view: &ViewSnapshot,
    width: usize,
    height: usize,
    focused: bool,
) -> Result<PaneRows> {
    if height == 0 || width == 0 {
        return Ok((Vec::new(), None));
    }
    let inset = view.right_inset.min(width - 1);
    let width = width - inset;
    let options = view.options.as_ref();
    let option = |name: &str| {
        options
            .and_then(|options| options.get(name))
            .and_then(|v| v.as_str())
    };
    let status = option("statusline") != Some("");
    let body_end = height - usize::from(status);
    let mut rows = Vec::new();
    let mut header = view
        .tabs
        .iter()
        .map(|tab| {
            if tab.active {
                format!("[{}]", tab.label)
            } else {
                tab.label.clone()
            }
        })
        .collect::<Vec<_>>();
    if !view.header.is_empty() {
        header.push(view.header.clone());
    }
    if !header.is_empty() && body_end > 0 {
        rows.push(row(fit(&header.join("  "), width), header_style(options)));
    }
    let header_height = rows.len();
    let height = body_end - header_height;
    let cursor = match &view.content {
        ViewContent::Text { lines } => {
            let metrics = view
                .text_metrics
                .as_ref()
                .context("text view has no document metrics")?;
            ensure!(metrics.tab_width > 0, "text view has zero tab width");
            let gutter = gutter_width(options, metrics.line_count.to_string().len(), width);
            let (body, cursor) = text::render(
                lines,
                &TextViewport {
                    width,
                    height,
                    gutter,
                    numbers: metrics.cursor_line.map_or_default(|cursor| {
                        crate::presentation::LineNumbers::new(options, &view.mode, focused, cursor)
                    }),
                    tab_width: metrics.tab_width,
                    horizontal_scroll: view.horizontal_scroll,
                    wrap_indicator: zess_plugin::text_wrap_indicator(&view.kind, options),
                    selection: Some(&view.selection),
                    mode: &view.mode,
                    focused,
                    readonly: view.kind != "text",
                },
            );
            rows.extend(body);
            cursor
        }
        ViewContent::Items { rows: source } => {
            let viewport = PreviewViewport {
                width,
                height,
                scroll: view.scroll,
                horizontal_scroll: view.horizontal_scroll,
                ..Default::default()
            };
            let selected = selected_ids(&view.selection, focused);
            if view.kind == "diff" {
                rows.extend(diff_rows(source, view, &viewport, selected));
            } else {
                render_items(
                    &mut rows,
                    source,
                    view.column_alignment,
                    &viewport,
                    selected,
                );
            }
            None
        }
    };
    rows.resize_with(body_end, FrameRow::default);
    if status {
        let spans = view
            .statusline
            .as_ref()
            .map_or_default(|statusline| statusline.render(width + inset, inset, focused));
        rows.push(FrameRow { spans });
    }
    Ok((
        rows,
        cursor.and_then(|(x, y)| Some((x, u16::try_from(usize::from(y) + header_height).ok()?))),
    ))
}

fn render_surface(
    surface: &SurfaceSnapshot,
    width: usize,
    height: usize,
    loading: &str,
) -> Result<Vec<FrameRow>> {
    let mut rows = Vec::new();
    let header = format!("{}{loading}", surface.header);
    if !header.is_empty() && height > 0 {
        rows.push(row(fit(&header, width), "ui.heading"));
    }
    let height = height - rows.len();
    match &surface.content {
        ViewContent::Items { rows: source } => {
            render_items(
                &mut rows,
                source,
                surface.column_alignment,
                &PreviewViewport {
                    width,
                    height,
                    scroll: surface.scroll,
                    horizontal_scroll: surface.horizontal_scroll,
                    ..Default::default()
                },
                &[],
            );
        }
        ViewContent::Text { lines } => {
            let metrics = surface
                .text_metrics
                .as_ref()
                .context("text surface has no document metrics")?;
            ensure!(metrics.tab_width > 0, "text surface has zero tab width");
            let (body, _) = text::render(
                lines,
                &TextViewport {
                    width,
                    height,
                    gutter: 0,
                    numbers: crate::presentation::LineNumbers::Absolute,
                    tab_width: metrics.tab_width,
                    horizontal_scroll: surface.horizontal_scroll,
                    wrap_indicator: surface.soft_wrap.then_some(""),
                    selection: None,
                    mode: "normal",
                    focused: false,
                    readonly: true,
                },
            );
            rows.extend(body);
        }
    }
    Ok(rows)
}

fn paint(row: &mut FrameRow, pane: FrameRow, x: usize, width: usize) {
    if x == 0 && row.spans.is_empty() && pane.spans.is_empty() {
        return;
    }
    let mut original = std::mem::take(&mut row.spans);
    let used = spans_width(&original);
    let mut left = if x >= used {
        if x > used {
            original.push(span(format!("{}│", " ".repeat(x - used - 1)), "window"));
        }
        std::mem::take(&mut original)
    } else if x == 0 {
        Vec::new()
    } else {
        clip_spans(original.clone(), x)
    };
    left.extend(clip_spans(pane.spans, width));
    if used > x + width {
        skip_columns(&mut original, x + width);
        left.extend(original.into_iter().filter(|span| !span.text.is_empty()));
    }
    row.spans = left;
}

#[expect(
    clippy::too_many_lines,
    reason = "The frame scales a single session layout into terminal coordinates and uses those rectangles to place each view or preview surface and its cursor."
)]
pub(crate) fn render(
    state: &SessionSnapshot,
    width: u16,
    height: u16,
    config: Option<&StatusConfig>,
    statuslines: &mut Statuslines,
    styles: HashMap<String, TextStyle>,
) -> Result<Frame> {
    let body_height = usize::from(height.saturating_sub(1));
    let mut frame = Frame {
        width,
        height,
        rows: vec![FrameRow::default(); body_height],
        styles,
        mouse_enabled: state.editor_options.mouse,
        status: state.status.message.clone(),
        ..Frame::default()
    };
    if let Some(id) = state.focused_view {
        ensure!(
            state.views.iter().any(|view| view.view_id == id),
            "focused view {id} is unavailable"
        );
    }
    let total_width = state
        .layout
        .iter()
        .map(|area| area.x.saturating_add(area.width))
        .max()
        .unwrap_or(0)
        .max(1);
    let total_height = state
        .layout
        .iter()
        .map(|area| area.y.saturating_add(area.height))
        .max()
        .unwrap_or(0)
        .max(1);
    for area in &state.layout {
        let scale_x = |x: usize| (x as u128 * u128::from(width) / total_width as u128) as usize;
        let scale_y = |y: usize| (y as u128 * body_height as u128 / total_height as u128) as usize;
        let x = scale_x(area.x);
        let y = scale_y(area.y);
        let w = scale_x(area.x.saturating_add(area.width)) - x;
        let h = scale_y(area.y.saturating_add(area.height)) - y;
        let (mut rows, cursor) = match (area.view_id, area.page_id, area.slot_id.as_deref()) {
            (Some(view_id), None, None) => {
                let view = state
                    .views
                    .iter()
                    .find(|view| view.view_id == view_id && view.buffer_id == area.buffer_id)
                    .with_context(|| {
                        format!(
                            "layout refers to missing view {view_id}, buffer {}",
                            area.buffer_id
                        )
                    })?;
                let focused = Some(view_id) == state.focused_view;
                if focused {
                    frame.cursor_shape = CursorShape::for_mode(&view.mode);
                }
                render_view(view, w, h, focused)?
            }
            (None, Some(page), Some(slot)) => {
                let surface = state
                    .surfaces
                    .iter()
                    .find(|s| {
                        s.page_id == page && s.slot_id == slot && s.buffer_id == area.buffer_id
                    })
                    .with_context(|| {
                        format!("layout refers to missing surface {slot} on page {page}")
                    })?;
                let loading = statuslines.show_loading(
                    &Target::Surface {
                        page,
                        slot: slot.into(),
                    },
                    surface
                        .loading
                        .then_some(LoadingScope::View(surface.buffer_id)),
                );
                let text = if loading {
                    loading_text(config, None)
                } else {
                    ""
                };
                (render_surface(surface, w, h, text)?, None)
            }
            _ => bail!("layout area has no unique view or surface"),
        };
        rows.resize_with(h, FrameRow::default);
        for (output, pane) in frame.rows[y..y + h].iter_mut().zip(rows) {
            paint(output, pane, x, w);
        }
        if let Some((column, line)) = cursor {
            frame.cursor = u16::try_from(x + usize::from(column))
                .ok()
                .zip(u16::try_from(y + usize::from(line)).ok());
        }
    }
    if let Some(prompt) = &state.prompt {
        ensure!(
            state
                .views
                .iter()
                .any(|view| view.view_id == prompt.owner_view
                    && view.buffer_id == prompt.owner_buffer),
            "prompt owner is unavailable"
        );
        ensure!(
            prompt.text.is_char_boundary(prompt.cursor),
            "prompt cursor is outside its input"
        );
        if confirmation(state).is_none() {
            crate::editor::render_prompt(
                &mut frame,
                &prompt.label,
                &prompt.text,
                prompt.cursor,
                prompt.error.as_deref(),
            );
        }
    }
    Ok(frame)
}
