use std::collections::VecDeque;

use super::*;

/// Leave room for a double-width grapheme even in narrow split panes.
pub fn wrap_indicator_width(indicator: &str, width: usize) -> usize {
    let (bytes, cells) =
        zess_ui::fitting_prefix(std::iter::once(indicator), width.saturating_sub(2));
    if bytes == indicator.len() { cells } else { 0 }
}

#[derive(Clone, Debug)]
pub(super) enum Viewport {
    Restored(Option<usize>),
    Visible {
        chars: ops::Range<usize>,
        first_column: usize,
        width: usize,
        tab_width: usize,
        indicator_width: usize,
        version: u64,
        hints_version: u64,
    },
}

impl Viewport {
    // A previous row boundary is a safe restart point until a reflow or edit.
    fn first_column(
        &self,
        anchor: usize,
        display: DisplayLayout<'_>,
        version: u64,
        hints_version: u64,
    ) -> Option<usize> {
        let Self::Visible {
            chars,
            first_column,
            width,
            tab_width,
            indicator_width,
            version: previous_version,
            hints_version: previous_hints,
        } = self
        else {
            return None;
        };
        (chars.start == anchor
            && *width == display.width
            && *tab_width == display.tab_width
            && Some(*indicator_width) == display.indicator_width
            && *previous_version == version
            && *previous_hints == hints_version)
            .then_some(*first_column)
    }

    pub(super) const fn anchor(&self) -> Option<usize> {
        match self {
            Self::Restored(anchor) => *anchor,
            Self::Visible { chars, .. } => Some(chars.start),
        }
    }
}

pub(super) struct Row {
    pub(super) chars: ops::Range<usize>,
    pub(super) first_column: usize,
    pub(super) continues: bool,
}

struct Layout<'a> {
    slice: RopeSlice<'a>,
    display: DisplayLayout<'a>,
    height: usize,
    cursor: usize,
    preserve_top: bool,
}

// Track both the source column for the protocol and the screen column for tabs.
// Helix's formatter assumes ASCII-leading graphemes occupy a single cell, but
// keycap sequences can occupy two cells in the terminal.
fn row_starts<'a>(
    text: RopeSlice<'a>,
    pos: usize,
    mut column: usize,
    display: DisplayLayout<'a>,
) -> impl Iterator<Item = (usize, usize)> {
    display
        .cells(text, pos, column != 0)
        .filter_map(move |cell| {
            let start = cell.starts_row.then_some((cell.position, column));
            if cell.line_end {
                column = 0;
            } else {
                column += source::cell_width(cell.grapheme, column, display.tab_width);
            }
            start
        })
}

impl Layout<'_> {
    fn rows(
        &self,
        start: (usize, usize),
        anchor: usize,
        vertical: isize,
        follow: bool,
    ) -> Vec<Row> {
        let mut starts =
            row_starts(self.slice.slice(start.0..), start.0, start.1, self.display).peekable();
        let mut rows = VecDeque::new();
        let mut top = None;
        let mut index = 0usize;
        let keep_at_anchor = vertical.min(0).unsigned_abs() + 1;
        let retained = self.height.max(keep_at_anchor);
        while let Some((start, first_column)) = starts.next() {
            let (next, continues) = match starts.peek() {
                Some(&(pos, column)) => (Some(pos), column != 0),
                None => (None, false),
            };
            let end = next.unwrap_or_else(|| self.slice.len_chars());
            if rows.len() == retained {
                rows.pop_front();
            }
            rows.push_back(Row {
                chars: start..end,
                first_column,
                continues,
            });
            if top.is_none() && next.is_none_or(|next| anchor < next) {
                top = Some(index.saturating_add_signed(vertical));
                if self.preserve_top {
                    // Discard rows before the requested start. At EOF a wheel step
                    // may use existing empty space but cannot create more.
                    rows.drain(..rows.len().saturating_sub(keep_at_anchor));
                }
            }
            if let Some(top) = top
                && index >= top.saturating_add(self.height - 1)
                && (!follow || next.is_none_or(|next| self.cursor < next))
            {
                rows.truncate(self.height);
                break;
            }
            index += 1;
        }
        rows.into()
    }
}

impl TextBuffer {
    /// Absolute character starts of the screen rows in one logical line.
    /// Reserve a cell at the line ending so moving the cursor never changes
    /// the number of rows in a projection.
    pub fn wrapped_line_starts(
        &self,
        line: usize,
        width: usize,
        indicator_width: usize,
    ) -> impl Iterator<Item = usize> + '_ {
        let start = self.rope.line_to_char(line);
        let text = self.rope.line(line);
        let tabs = self.tab_width();
        let continuations = (text.len_chars() >= width.div_ceil(tabs.max(2))).then(|| {
            let end = helix_core::line_ending::rope_end_without_line_ending(&text);
            row_starts(
                text.slice(..end),
                start,
                0,
                DisplayLayout {
                    width,
                    tab_width: tabs,
                    indicator_width: Some(indicator_width),
                    hints: &[],
                },
            )
            .skip(1)
            .map(|(pos, _)| pos)
        });
        std::iter::once(start).chain(continuations.into_iter().flatten())
    }

    pub(super) fn layout_wrapped_view(
        &mut self,
        id: u64,
        width: usize,
        height: usize,
        vertical: isize,
        indicator_width: usize,
    ) -> Vec<Row> {
        self.ensure_view(id);
        self.refresh_cursors();
        let tab_width = self.tab_width();
        let slice = self.rope.slice(..);
        let view = self.views.get_mut(&id).unwrap();
        view.projection = None;
        let previous_height = view.viewport_height;
        view.viewport_width = width;
        view.viewport_height = height;
        view.horizontal_scroll = 0;
        view.horizontal_layout = None;
        view.scroll = view.scroll.min(slice.len_lines() - 1);
        if width == 0 || height == 0 {
            view.visible_lines = 0..0;
            return Vec::new();
        }
        let jump = view.take_jump();
        if matches!(view.wrapped, Some(Viewport::Restored(None))) {
            view.scroll_intent = ScrollIntent::Follow;
        }

        let cursor = view.cursor_char(slice);
        let follow = view.scroll_mode() == ScrollMode::FollowSelection;
        let (anchor, vertical) = if jump {
            let offset = zess_ui::jump_cursor_offset(height, 1, 0);
            let offset =
                isize::try_from(offset).expect("the midpoint of a usize height fits in isize");
            (cursor, -offset)
        } else {
            let mut anchor = view
                .wrapped
                .as_ref()
                .and_then(Viewport::anchor)
                .filter(|&pos| pos <= slice.len_chars() && slice.char_to_line(pos) == view.scroll)
                .unwrap_or_else(|| slice.line_to_char(view.scroll));
            if follow {
                let first = view.cursor.0.saturating_sub(height - 1);
                anchor = anchor.clamp(slice.line_to_char(first), cursor);
            }
            (anchor, vertical)
        };

        let display = DisplayLayout {
            width,
            tab_width,
            hints: &view.inlay_hints,
            indicator_width: Some(indicator_width),
        };
        let line = slice.char_to_line(anchor);
        let back = vertical.min(0).unsigned_abs();
        let previous_column = view.wrapped.as_ref().and_then(|viewport| {
            viewport.first_column(anchor, display, self.version, view.hints_version)
        });
        let start = match previous_column {
            Some(column) if back == 0 => (anchor, column),
            _ => (slice.line_to_char(line.saturating_sub(back)), 0),
        };

        let layout = Layout {
            slice,
            display,
            height,
            cursor,
            preserve_top: follow || (previous_column.is_some() && previous_height == height),
        };
        let mut rows = layout.rows(start, anchor, vertical, follow);
        if !layout.preserve_top && rows.len() < height && start.0 != 0 {
            let previous = slice.line_to_char(line.saturating_sub(back.max(height - 1)));
            if previous < start.0 {
                rows = layout.rows((previous, 0), anchor, vertical, follow);
            }
        }
        if let (Some(first), Some(last)) = (rows.first(), rows.last()) {
            view.scroll = slice.char_to_line(first.chars.start);
            view.visible_lines = view.scroll..slice.char_to_line(last.chars.start) + 1;
            view.wrapped = Some(Viewport::Visible {
                chars: first.chars.start..last.chars.end,
                first_column: first.first_column,
                width,
                tab_width,
                indicator_width,
                version: self.version,
                hints_version: view.hints_version,
            });
        }
        rows
    }

    pub fn render_wrapped(
        &mut self,
        id: u64,
        width: usize,
        height: usize,
        focused: bool,
        indicator: &str,
    ) -> RenderResult {
        let indicator_width = wrap_indicator_width(indicator, width);
        let ranges: Vec<_> = self
            .layout_wrapped_view(id, width, height, 0, indicator_width)
            .into_iter()
            .map(|row| row.chars)
            .collect();
        self.paint_wrapped(id, width, &ranges, focused, None, indicator)
    }

    /// Paints visible screen rows in source order. Each range contains absolute
    /// character offsets, including any line ending on the final row of a line.
    pub fn render_wrapped_projected(
        &mut self,
        id: u64,
        width: usize,
        rows: Vec<ops::Range<usize>>,
        focused: bool,
        selection_override: Option<&[ops::Range<usize>]>,
        indicator: &str,
    ) -> RenderResult {
        self.ensure_view(id);
        self.refresh_cursors();
        let view = self.views.get_mut(&id).unwrap();
        view.wrapped = None;
        view.visible_lines = 0..0;
        view.viewport_width = width;
        view.viewport_height = rows.len();
        view.horizontal_scroll = 0;
        view.horizontal_layout = None;
        view.scroll = rows
            .first()
            .map_or(0, |row| self.rope.char_to_line(row.start));
        let result = self.paint_wrapped(id, width, &rows, focused, selection_override, indicator);
        self.views.get_mut(&id).unwrap().projection = Some(Projection::WrappedRows(rows));
        result
    }

    fn paint_wrapped(
        &mut self,
        id: u64,
        width: usize,
        ranges: &[ops::Range<usize>],
        focused: bool,
        selection_override: Option<&[ops::Range<usize>]>,
        indicator: &str,
    ) -> RenderResult {
        let tab_width = self.tab_width();
        let view = self.views.get_mut(&id).unwrap();
        let slice = self.rope.slice(..);
        let indicator_width = wrap_indicator_width(indicator, width);
        let source_lines: Vec<_> = ranges
            .iter()
            .map(|row| {
                let line = slice.char_to_line(row.start);
                (row.start == slice.line_to_char(line)).then_some(line)
            })
            .collect();
        let display = DisplayLayout {
            width,
            tab_width,
            indicator_width: Some(indicator_width),
            hints: if view.wrapped.is_some() {
                &view.inlay_hints
            } else {
                &[]
            },
        };
        let cursor_char = view.cursor_char(slice);
        let cursor = if focused || view.jump_pending() {
            ranges.iter().enumerate().find_map(|(y, row)| {
                let at_eof = cursor_char == slice.len_chars()
                    && row.end == cursor_char
                    && slice.char_to_line(row.start) == view.cursor.0;
                if !(row.contains(&cursor_char) || at_eof) {
                    return None;
                }
                let cell = display
                    .cells(
                        slice.slice(row.clone()),
                        row.start,
                        source_lines[y].is_none(),
                    )
                    .find(|cell| cell.position == cursor_char)?;
                if cell.starts_row && cell.position != row.start || cell.column >= width {
                    return None;
                }
                let x = cell.column;
                Some((u16::try_from(x).ok()?, u16::try_from(y).ok()?))
            })
        } else {
            None
        };
        let jump_labels = view.jump_labels(slice);
        let mut rows = Vec::new();
        let mut hit_positions = Vec::new();
        view.highlights.begin_frame(self.language.as_ref());
        // Keep syntax queries within each visible run, skipping folded text.
        for run in ranges.chunk_by(|a, b| a.end == b.start) {
            let (painted, hits) = paint_text(
                &self.rope,
                &mut self.language,
                Some(&mut view.highlights),
                self.readonly,
                TextPaint {
                    display,
                    wrapped_rows: Some(WrappedRows {
                        ranges: run,
                        source_lines: &source_lines[rows.len()..][..run.len()],
                        indicator,
                        indicator_width,
                    }),
                    viewport: PreviewViewport {
                        width,
                        height: run.len(),
                        ..PreviewViewport::default()
                    },
                    selection: selection_override.is_none().then_some(&view.selection),
                    projected_selection: selection_override,
                    focused,
                    jump_labels: &jump_labels,
                },
            );
            if rows.is_empty() {
                rows = painted;
                hit_positions = hits;
            } else {
                rows.extend(painted);
                hit_positions.extend(hits);
            }
        }
        RenderResult {
            hit_positions,
            source_lines,
            rows,
            cursor: view.rendered_cursor(cursor, focused),
            scroll: view.scroll,
        }
    }
}
