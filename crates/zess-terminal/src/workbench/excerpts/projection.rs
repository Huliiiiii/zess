use std::collections::BTreeSet;

use anyhow::Result;
use zess_plugin::{PreviewArea, StatusConfig};
use zess_protocol::SessionSnapshot;
use zess_text::{TextBuffer, wrap_indicator_width};
use zess_ui::{Frame, FrameRow, MouseEvent, MouseKind, fit};

use super::{Documents, ExcerptView, File, Range, SectionPosition, Source};
use crate::{
    multi_buffer::{
        FileHeader, LinePositions, SectionLayout, VisibleSection, file_header, render_lines,
    },
    presentation::{
        ChangedLine, InlineChange, LineNumbers, gutter_width, header_style, line_number_text,
        paint_source_ranges,
    },
    statusline::{Statuslines, loading_text},
    workbench::{
        presentation::{add_rows, document_title, span},
        text_view_options,
    },
};

#[derive(Default)]
pub(super) struct Viewport {
    area: Option<PreviewArea>,
    // The drawn top may differ from the saved position while its file is loading.
    top: SectionPosition,
    pub(super) cursor_visible: bool,
    heights: Vec<usize>,
    hits: Vec<Option<Hit>>,
    drag: Option<Drag>,
}

struct Hit {
    row: SectionPosition,
    revision: u64,
    x: usize,
    positions: Vec<usize>,
}

struct Drag {
    file: usize,
    revision: u64,
    anchor: usize,
}

struct Layout<'a> {
    rows: Vec<Row>,
    numbers: usize,
    positions: LinePositions,
    numbering: LineNumbers,
    marker: usize,
    results: bool,
    width: usize,
    indicator: Option<&'a str>,
}

enum Row {
    Separator,
    Text { line: usize, chars: Range<usize> },
}

struct Highlights {
    ranges: Vec<Range<usize>>,
    points: BTreeSet<usize>,
}

impl Highlights {
    fn new(file: &File) -> Self {
        let mut ranges = Vec::new();
        let mut points = BTreeSet::new();
        for range in file.ranges() {
            if range.is_empty() {
                points.insert(range.start);
            } else {
                ranges.push(range);
            }
        }
        // Only the painter needs disjoint ranges. Navigation still visits each location.
        ranges.sort_unstable_by_key(|range| range.start);
        ranges.dedup_by(|next, previous| {
            if next.start > previous.end {
                return false;
            }
            previous.end = previous.end.max(next.end);
            true
        });
        Self { ranges, points }
    }

    fn contains_line(&self, text: &TextBuffer, line: usize) -> bool {
        let start = text.line_to_char(line);
        let end = text.line_to_char(line + 1);
        let index = self.ranges.partition_point(|range| range.end <= start);
        self.ranges
            .get(index)
            .is_some_and(|range| range.start < end)
    }
}

impl<'a> Layout<'a> {
    fn new(
        file: &File,
        documents: &Documents,
        width: usize,
        results: bool,
        focused: bool,
        state: &'a SessionSnapshot,
        config: Option<&'a StatusConfig>,
    ) -> Self {
        let (_, kind, options) = text_view_options(state, file.pane, config);
        let marker = usize::from(!results && width > 1);
        let lines = documents.line_count(file.pane.buffer_id).unwrap_or(1);
        let numbers = gutter_width(Some(options), lines.to_string().len(), width - marker);
        let indicator = zess_plugin::text_wrap_indicator(kind, Some(options));
        let mut layout = Self {
            rows: Vec::new(),
            numbers,
            positions: LinePositions::default(),
            numbering: LineNumbers::Absolute,
            marker,
            results,
            indicator,
            width: width - marker - numbers,
        };
        if let Some(text) = documents.text(file.pane.buffer_id) {
            let pane = file.pane;
            let cursor = documents
                .mode(pane.buffer_id, pane.view_id)
                .map_or_default(|mode| {
                    LineNumbers::new(
                        Some(options),
                        mode,
                        focused && numbers > 0,
                        text.view(pane.view_id).cursor().0,
                    )
                });
            layout.project(file, text, matches!(cursor, LineNumbers::Relative(_)));
            if let LineNumbers::Relative(line) = cursor {
                layout.numbering = layout.positions.anchored_at(line);
            }
        }
        layout
    }

    fn project(&mut self, file: &File, text: &TextBuffer, relative: bool) {
        let prefix = self
            .indicator
            .map(|indicator| wrap_indicator_width(indicator, self.width));
        let mut first = 0;
        for lines in file.excerpts(text) {
            if !self.rows.is_empty() {
                self.rows.push(Row::Separator);
            }
            if relative {
                self.positions.push(lines.clone(), first);
            }
            first += lines.len();
            for line in lines {
                let mut start = text.line_to_char(line);
                let end = text.line_to_char(line + 1);
                let continuations = prefix
                    .into_iter()
                    .flat_map(|prefix| text.wrapped_line_starts(line, self.width, prefix).skip(1));
                for boundary in continuations.chain(std::iter::once(end)) {
                    let chars = start..boundary;
                    self.rows.push(Row::Text { line, chars });
                    start = boundary;
                }
            }
        }
    }

    fn cursor(&self, text: &TextBuffer, view: u64) -> Option<usize> {
        let view = text.view(view);
        let primary = view.selection().primary();
        let cursor = if view.text_mode() == zess_text::TextMode::Insert {
            primary.head
        } else {
            primary.cursor(text.rope().slice(..))
        };
        self.rows.iter().rposition(|row| {
            matches!(row, Row::Text { line, chars }
            if *line == view.cursor().0 && chars.start <= cursor)
        })
    }

    fn render_text(
        &self,
        rows: &[Row],
        text: &mut TextBuffer,
        view: u64,
        focused: bool,
    ) -> zess_text::RenderResult {
        let sources = rows.iter().filter_map(|row| match row {
            Row::Text { line, chars } => Some((*line, chars)),
            Row::Separator => None,
        });
        if let Some(indicator) = self.indicator {
            let fragments = sources.map(|(_, chars)| chars.clone()).collect();
            text.render_wrapped_projected(view, self.width, fragments, focused, None, indicator)
        } else {
            render_lines(
                text,
                view,
                self.width,
                sources.map(|(line, _)| line),
                focused,
                None,
            )
        }
    }

    fn paint(
        &self,
        viewport: &mut Viewport,
        frame: &mut Frame,
        section: &VisibleSection,
        text: &mut TextBuffer,
        file: &File,
        focused: bool,
    ) {
        let view = file.pane.view_id;
        let highlights = Highlights::new(file);
        let area = section.body;
        let first = section.first_display_row;
        let rows = &self.rows[first..first + area.height];
        let rendered = self.render_text(rows, text, view, focused);
        let x = area.x + self.marker + self.numbers;
        let mut painted = rendered
            .rows
            .into_iter()
            .zip(rendered.hit_positions)
            .zip(rendered.source_lines)
            .enumerate();
        let mut output = Vec::with_capacity(area.height);
        for (y, row) in rows.iter().enumerate() {
            let Row::Text { line, chars } = row else {
                output.push(FrameRow {
                    spans: vec![span(fit("…", area.width), "comment")],
                });
                continue;
            };
            let (source_row, ((mut row, positions), number)) = painted
                .next()
                .expect("each projected text row was rendered");
            if let Some((column, line)) = rendered.cursor
                && usize::from(line) == source_row
            {
                frame.cursor = u16::try_from(x + usize::from(column))
                    .ok()
                    .zip(u16::try_from(area.y + y).ok());
            }
            let matched_line = highlights.contains_line(text, *line);
            if self.results {
                paint_source_ranges(
                    &mut row.spans,
                    &positions,
                    &highlights.ranges,
                    |span, matched| {
                        if !matched
                            || matches!(span.style.as_str(), "cursor" | zess_ui::JUMP_LABEL_STYLE)
                        {
                            return;
                        }
                        if zess_ui::SelectionStyle::parse(&span.style).is_some() {
                            span.style = zess_ui::SELECTION_MATCH_STYLE.into();
                        } else {
                            span.base_style = Some(std::mem::replace(
                                &mut span.style,
                                zess_ui::MATCH_STYLE.into(),
                            ));
                        }
                    },
                );
            } else if matched_line {
                ChangedLine::Added.with_marker(None).paint_ranges(
                    &mut row.spans,
                    self.width,
                    &positions,
                    &InlineChange::Words(&highlights.ranges),
                );
            }
            if self.numbers > 0 {
                let label = number.map_or_else(
                    || " ".repeat(self.numbers),
                    |line| {
                        let display = self.positions.position(line).map_or(line + 1, |position| {
                            self.numbering.number_at(line + 1, position)
                        });
                        line_number_text(display, self.numbers)
                    },
                );
                let current = focused && number == Some(text.view(view).cursor().0);
                row.spans.insert(
                    0,
                    span(label, if current { "linenr.current" } else { "linenr" }),
                );
            }
            if self.marker > 0 {
                // A full final line can have a separate empty row for its EOF cell.
                let eof = first + y + 1 == self.rows.len() && chars.end == text.rope().len_chars();
                let mark = if highlights.points.range(chars.clone()).next().is_some()
                    || (eof && highlights.points.contains(&chars.end))
                {
                    span("−", "deleted")
                } else if matched_line {
                    ChangedLine::Added.gutter()
                } else {
                    span(" ", "linenr")
                };
                row.spans.insert(0, mark);
            }
            let screen_row = area.y + y - viewport.area.expect("the viewport has been laid out").y;
            viewport.hits[screen_row] = Some(Hit {
                row: SectionPosition {
                    file: section.file,
                    row: first + y + 1,
                },
                revision: text.version(),
                x,
                positions,
            });
            output.push(row);
        }
        add_rows(frame, area, output);
    }
}

impl ExcerptView {
    pub(in crate::workbench) fn render(
        &mut self,
        frame: &mut Frame,
        area: PreviewArea,
        documents: &mut Documents,
        focused: bool,
        state: &SessionSnapshot,
        (config, statuslines): (Option<&StatusConfig>, &mut Statuslines),
    ) {
        if area.width == 0 || area.height == 0 {
            self.viewport = Viewport::default();
            return;
        }
        let layouts: Vec<_> = self
            .buffer
            .documents()
            .iter()
            .enumerate()
            .map(|(index, file)| {
                Layout::new(
                    file,
                    documents,
                    area.width,
                    self.is_results(),
                    focused && self.active == index,
                    state,
                    config,
                )
            })
            .collect();
        let visible = self.layout(&layouts, area, documents);
        for section in visible {
            let file = &self.buffer.documents()[section.file];
            let (view, _, options) = text_view_options(state, file.pane, config);
            if let Some(header) = section.header {
                let buffer = state
                    .buffers
                    .iter()
                    .find(|buffer| buffer.id == file.pane.buffer_id);
                let title = document_title(state, view, buffer);
                let row = file_header(
                    FileHeader {
                        title: &title,
                        style: header_style(Some(options)),
                        modified_before_edit: file.modified_before_edit,
                    },
                    header.width,
                    Some(file.pane),
                    documents,
                    state,
                    config,
                );
                add_rows(frame, header, vec![row]);
            }
            if section.body.height == 0 {
                continue;
            }
            let (message, style) = match &file.source {
                Source::Waiting { deadline, .. } => {
                    if !statuslines.show_loading_at(*deadline) {
                        continue;
                    }
                    (loading_text(config, Some(options)), "comment")
                }
                Source::Outdated(_) => ("Locations are out of date", "error"),
                Source::Loaded(_) => {
                    if let Some(text) = documents.text_mut(file.pane.buffer_id) {
                        layouts[section.file].paint(
                            &mut self.viewport,
                            frame,
                            &section,
                            text,
                            file,
                            focused && self.active == section.file,
                        );
                    }
                    continue;
                }
            };
            add_rows(
                frame,
                section.body,
                vec![FrameRow {
                    spans: vec![span(fit(message, area.width), style)],
                }],
            );
        }
    }

    fn layout(
        &mut self,
        layouts: &[Layout<'_>],
        area: PreviewArea,
        documents: &Documents,
    ) -> Vec<VisibleSection> {
        let sections = SectionLayout::new(layouts.len(), |file| layouts[file].rows.len().max(1));
        let size = (area.width, area.height);
        if self
            .viewport_size
            .replace(size)
            .is_some_and(|old| old != size)
        {
            self.reveal();
        }
        let waiting = matches!(
            self.buffer.documents()[self.top.file].source,
            Source::Waiting { .. }
        );
        let mut top = self.top;
        top.row = top.row.min(sections.rows(top.file) - 1);
        let pane = self.active_document();
        self.viewport.cursor_visible = false;
        if self.ready()
            && let Some(text) = documents.text(pane.buffer_id)
            && let Some(row) = layouts[self.active].cursor(text, pane.view_id)
        {
            let cursor = SectionPosition {
                file: self.active,
                row: row + 1,
            };
            let visible = sections.offset(top, cursor, area.height).is_some();
            let jump = text.view(pane.view_id).jump_pending();
            if jump || (self.reveal_cursor && !visible) {
                let before = if jump {
                    zess_ui::jump_cursor_offset(area.height, 1, 0)
                } else if cursor < top {
                    0
                } else {
                    area.height - 1
                };
                top = sections.shifted(
                    cursor,
                    -isize::try_from(before).expect("terminal height fits an isize"),
                );
            }
            self.viewport.cursor_visible = visible || self.reveal_cursor || jump;
            if !waiting {
                self.reveal_cursor = false;
            }
        }
        if !waiting {
            self.top = top;
        }
        self.viewport.top = top;
        self.viewport.area = Some(area);
        self.viewport.hits.clear();
        self.viewport.hits.resize_with(area.height, || None);
        self.viewport.heights = layouts
            .iter()
            .map(|layout| layout.rows.len().max(1))
            .collect();
        sections.visible(top, area)
    }

    pub(in crate::workbench) fn mouse(
        &mut self,
        event: &MouseEvent,
        scroll_lines: usize,
        documents: &mut Documents,
    ) -> Result<bool> {
        let viewport = &mut self.viewport;
        if event.kind != MouseKind::Drag {
            viewport.drag = None;
        }
        let Some(area) = viewport
            .area
            .filter(|area| area.contains(event.column.into(), event.row.into()))
        else {
            return Ok(false);
        };
        let sections = SectionLayout::new(viewport.heights.len(), |file| viewport.heights[file]);
        match event.kind {
            MouseKind::ScrollUp | MouseKind::ScrollDown => {
                let delta = isize::try_from(scroll_lines).unwrap_or(isize::MAX);
                let delta = if event.kind == MouseKind::ScrollUp {
                    -delta
                } else {
                    delta
                };
                let last = SectionPosition {
                    file: self.buffer.documents().len() - 1,
                    row: viewport.heights[self.buffer.documents().len() - 1],
                };
                let last_full_page = sections.shifted(
                    last,
                    -isize::try_from(area.height - 1).expect("terminal height fits an isize"),
                );
                let limit = last_full_page.max(viewport.top);
                self.top = sections.shifted(viewport.top, delta).min(limit);
                viewport.top = self.top;
                viewport.cursor_visible = false;
                self.reveal_cursor = false;
                let pane = self.active_document();
                if self.ready()
                    && let Some(text) = documents.text_for_view(pane)
                {
                    text.set_scroll_mode(pane.view_id, zess_ui::ScrollMode::UserControlled);
                }
            }
            MouseKind::Press | MouseKind::DoubleClick | MouseKind::Drag => {
                let Some(hit) = &viewport.hits[usize::from(event.row) - area.y] else {
                    return Ok(true);
                };
                if sections.at_screen_row(viewport.top, area, event.row) != Some(hit.row) {
                    return Ok(true);
                }
                let pane = self.buffer.documents()[hit.row.file].pane;
                let Some(&position) = usize::from(event.column)
                    .checked_sub(hit.x)
                    .and_then(|x| hit.positions.get(x))
                else {
                    return Ok(true);
                };
                if documents.is_reloading(pane.buffer_id)
                    || documents
                        .text(pane.buffer_id)
                        .is_none_or(|text| text.version() != hit.revision)
                {
                    return Ok(true);
                }
                let extend = event.kind == MouseKind::Drag;
                if extend {
                    let Some(drag) = &viewport.drag else {
                        return Ok(true);
                    };
                    if drag.file != hit.row.file
                        || drag.revision != hit.revision
                        || self.active != drag.file
                    {
                        return Ok(true);
                    }
                    let text = documents
                        .text(pane.buffer_id)
                        .expect("the displayed source version is current");
                    let from = text.rope().char_to_line(drag.anchor);
                    let to = text.rope().char_to_line(position);
                    if !self.buffer.documents()[self.active]
                        .excerpts(text)
                        .iter()
                        .any(|lines| lines.contains(&from) && lines.contains(&to))
                    {
                        return Ok(true);
                    }
                } else {
                    viewport.drag = Some(Drag {
                        file: hit.row.file,
                        revision: hit.revision,
                        anchor: position,
                    });
                }
                documents.edit(pane.buffer_id, pane.view_id, |text| {
                    text.select_at(pane.view_id, position, extend);
                    Ok(zess_text::TextEffect::default())
                })?;
                self.active = hit.row.file;
                self.reveal();
            }
            MouseKind::Release => {}
        }
        Ok(true)
    }
}
