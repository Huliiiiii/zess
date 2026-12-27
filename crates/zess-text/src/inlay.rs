use helix_core::unicode::segmentation::UnicodeSegmentation;
use zess_protocol::{InlayHint, InlayHintKind};

use super::*;

impl TextBuffer {
    /// Replaces the annotations for one view of the current document revision.
    pub fn set_inlay_hints(&mut self, id: u64, mut hints: Vec<InlayHint>) {
        self.ensure_view(id);
        let slice = self.rope.slice(..);
        hints.retain(|hint| hint.position <= slice.len_chars());
        hints.sort_by_key(|hint| hint.position);
        for hint in &mut hints {
            hint.position =
                helix_core::graphemes::ensure_grapheme_boundary_prev(slice, hint.position);
            if hint.label.chars().any(char::is_control) {
                hint.label = hint.label.chars().map(printable_character).collect();
            }
        }
        let view = self.views.get_mut(&id).unwrap();
        if view.inlay_hints != hints {
            view.inlay_hints = hints;
            view.hints_version += 1;
        }
    }

    /// Zero-based logical lines in the last ordinary text frame, excluding the end line.
    pub fn visible_lines(&self, id: u64) -> ops::Range<usize> {
        self.views
            .get(&id)
            .map_or(0..0, |view| view.visible_lines.clone())
    }
}

fn hint_cells(hints: &[InlayHint]) -> impl Iterator<Item = (&str, &'static str, usize)> {
    hints.iter().flat_map(|hint| {
        let role = match hint.kind {
            InlayHintKind::Type => "ui.virtual.inlay-hint.type",
            InlayHintKind::Parameter => "ui.virtual.inlay-hint.parameter",
            InlayHintKind::Other => "ui.virtual.inlay-hint",
        };
        let padding = (" ", "", 1);
        hint.padding_left
            .then_some(padding)
            .into_iter()
            .chain(
                hint.label
                    .graphemes(true)
                    .map(move |g| (g, role, UnicodeWidthStr::width(g).max(1))),
            )
            .chain(hint.padding_right.then_some(padding))
    })
}

/// One source grapheme and its inseparable prefix of zero-source-width annotations.
pub(super) struct Cell<'a> {
    pub grapheme: RopeSlice<'a>,
    pub position: usize,
    pub column: usize,
    pub width: usize,
    pub starts_row: bool,
    pub line_end: bool,
    pub hints: &'a [InlayHint],
    prefix_start: usize,
}

impl Cell<'_> {
    pub fn cursor_width(&self, width: usize) -> usize {
        if self.line_end || self.grapheme == "\t" {
            1
        } else {
            self.width.min(width.max(1))
        }
    }

    pub fn line_width(&self) -> usize {
        self.column + usize::from(!self.hints.is_empty())
    }

    pub fn paint_hints(
        &self,
        spans: &mut Vec<Span>,
        hits: &mut Vec<usize>,
        visible: &ops::Range<usize>,
    ) {
        if self.hints.is_empty() {
            return;
        }
        let mut x = self.prefix_start;
        for (text, style, width) in hint_cells(self.hints) {
            let end = x + width;
            if end > self.column || x >= visible.end {
                break;
            }
            let count = end.min(visible.end).saturating_sub(x.max(visible.start));
            if count > 0 {
                hits.extend(std::iter::repeat_n(self.position, count));
                let value = if count == width && UnicodeWidthStr::width(text) > 0 {
                    text
                } else {
                    &" ".repeat(count)
                };
                if let Some(last) = spans
                    .last_mut()
                    .filter(|span| span.style == style && span.base_style.is_none())
                {
                    last.text.push_str(value);
                } else {
                    spans.push(Span {
                        text: value.into(),
                        style: style.into(),
                        base_style: None,
                    });
                }
            }
            x = end;
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct DisplayLayout<'a> {
    pub hints: &'a [InlayHint],
    pub width: usize,
    pub tab_width: usize,
    pub indicator_width: Option<usize>,
}

impl<'a> DisplayLayout<'a> {
    pub fn cells(
        self,
        text: RopeSlice<'a>,
        mut position: usize,
        continuation: bool,
    ) -> impl Iterator<Item = Cell<'a>> {
        let mut hints = &self.hints[self.hints.partition_point(|hint| hint.position < position)..];
        let mut x = if continuation {
            self.indicator_width.unwrap_or(0)
        } else {
            0
        };
        let mut first = true;
        text.graphemes()
            .chain(std::iter::once(text.slice(..0)))
            .map(move |grapheme| {
                let newline = LineEnding::from_rope_slice(&grapheme).is_some();
                let at_position = if hints.first().is_some_and(|hint| hint.position == position) {
                    let count = hints.partition_point(|hint| hint.position == position);
                    let (group, rest) = hints.split_at(count);
                    hints = rest;
                    group
                } else {
                    &[]
                };
                let mut cell = Cell {
                    position,
                    grapheme,
                    column: x,
                    width: source::cell_width(grapheme, x, self.tab_width),
                    starts_row: first,
                    line_end: newline || grapheme.len_chars() == 0,
                    hints: at_position,
                    prefix_start: x,
                };
                if !at_position.is_empty() {
                    self.fit_hints(&mut cell);
                }
                if let Some(indicator) = self.indicator_width
                    && !first
                    && cell.column + cell.width > self.width
                {
                    cell.prefix_start = indicator;
                    cell.starts_row = true;
                    self.fit_hints(&mut cell);
                }
                first = newline;
                x = if newline { 0 } else { cell.column + cell.width };
                position += grapheme.len_chars();
                cell
            })
    }

    fn fit_hints(self, cell: &mut Cell<'_>) {
        let wrapped_start = self.indicator_width.is_some() && cell.starts_row;
        let start = if wrapped_start { cell.prefix_start } else { 0 };
        // A tab ends at the next stop after the hints. Keep that stop on the row.
        let limit = if cell.grapheme == "\t" {
            if wrapped_start {
                self.width / self.tab_width * self.tab_width
            } else {
                self.width
            }
            .saturating_sub(1)
        } else {
            self.width.saturating_sub(cell.width)
        };
        let mut available = limit.saturating_sub(start);
        cell.column = cell.prefix_start;
        for (_, _, width) in hint_cells(cell.hints) {
            if width > available {
                break;
            }
            available -= width;
            cell.column += width;
        }
        cell.width = source::cell_width(cell.grapheme, cell.column, self.tab_width);
    }
}
