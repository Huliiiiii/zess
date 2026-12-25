use std::collections::VecDeque;

use super::*;

#[derive(Clone)]
pub(super) enum Viewport {
    Restored(Option<usize>),
    Visible {
        chars: ops::Range<usize>,
        first_column: usize,
        width: usize,
        tab_width: usize,
        version: u64,
    },
}

impl Viewport {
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
}

struct Layout<'a> {
    slice: RopeSlice<'a>,
    width: usize,
    height: usize,
    tab_width: usize,
    cursor: usize,
}

// Track both the source column for the protocol and the screen column for tabs.
// Helix's formatter assumes ASCII-leading graphemes occupy a single cell, but
// keycap sequences can occupy two cells in the terminal.
fn row_starts(
    text: RopeSlice<'_>,
    mut pos: usize,
    mut column: usize,
    width: usize,
    tab_width: usize,
    cursor: usize,
) -> impl Iterator<Item = (usize, usize)> {
    let mut x = 0;
    text.graphemes()
        .chain(std::iter::once(text.slice(..0)))
        .filter_map(move |g| {
            let newline = LineEnding::from_rope_slice(&g).is_some();
            let cells = source::cell_width(g, x, tab_width);
            if (pos == cursor || (!newline && g.len_chars() > 0)) && x > 0 && x + cells > width {
                x = 0;
            }
            let start = (x == 0).then_some((pos, column));
            if newline {
                x = 0;
                column = 0;
            } else {
                x += source::cell_width(g, x, tab_width);
                column += source::cell_width(g, column, tab_width);
            }
            pos += g.len_chars();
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
        let mut starts = row_starts(
            self.slice.slice(start.0..),
            start.0,
            start.1,
            self.width,
            self.tab_width,
            self.cursor,
        )
        .peekable();
        let mut rows = VecDeque::new();
        let mut top = None;
        let mut index = 0usize;
        let retained = self.height.max(vertical.min(0).unsigned_abs() + 1);
        while let Some((start, first_column)) = starts.next() {
            let next = starts.peek().map(|&(pos, _)| pos);
            let end = next.unwrap_or_else(|| self.slice.len_chars());
            if rows.len() == retained {
                rows.pop_front();
            }
            rows.push_back(Row {
                chars: start..end,
                first_column,
            });
            if top.is_none() && next.is_none_or(|next| anchor < next) {
                top = Some(index.saturating_add_signed(vertical));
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
    ) -> impl Iterator<Item = usize> + '_ {
        let start = self.rope.line_to_char(line);
        let text = self.rope.line(line);
        let tabs = self.tab_width();
        let continuations = (text.len_chars() >= width.div_ceil(tabs.max(2))).then(|| {
            let end = helix_core::line_ending::rope_end_without_line_ending(&text);
            row_starts(text.slice(..end), start, 0, width, tabs, start + end)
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
    ) -> Vec<Row> {
        self.ensure_view(id);
        self.refresh_cursors();
        let tab_width = self.tab_width();
        let slice = self.rope.slice(..);
        let view = self.views.get_mut(&id).unwrap();
        view.projection = None;
        view.viewport_width = width;
        view.viewport_height = height;
        view.viewport_version = self.version;
        view.horizontal_scroll = 0;
        view.scroll = view.scroll.min(slice.len_lines() - 1);
        if width == 0 || height == 0 {
            return Vec::new();
        }
        if matches!(view.wrapped, Some(Viewport::Restored(None))) {
            view.scroll_mode = ScrollMode::FollowSelection;
        }

        let cursor = view.cursor_char(slice);
        let follow = view.scroll_mode == ScrollMode::FollowSelection;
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

        // A previous row boundary is a safe restart point until a reflow or edit.
        let line = slice.char_to_line(anchor);
        let back = vertical.min(0).unsigned_abs();
        let start = match &view.wrapped {
            Some(Viewport::Visible {
                chars,
                first_column,
                width: previous_width,
                tab_width: tabs,
                version,
            }) if back == 0
                && chars.start == anchor
                && *previous_width == width
                && *tabs == tab_width
                && *version == self.version =>
            {
                (anchor, *first_column)
            }
            _ => (slice.line_to_char(line.saturating_sub(back)), 0),
        };

        let layout = Layout {
            slice,
            width,
            height,
            tab_width,
            cursor,
        };
        let mut rows = layout.rows(start, anchor, vertical, follow);
        if !follow && rows.len() < height && start.0 != 0 {
            let previous = slice.line_to_char(line.saturating_sub(back.max(height - 1)));
            if previous < start.0 {
                rows = layout.rows((previous, 0), anchor, vertical, follow);
            }
        }
        if let (Some(first), Some(last)) = (rows.first(), rows.last()) {
            view.scroll = slice.char_to_line(first.chars.start);
            view.wrapped = Some(Viewport::Visible {
                chars: first.chars.start..last.chars.end,
                first_column: first.first_column,
                width,
                tab_width,
                version: self.version,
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
    ) -> RenderResult {
        let ranges: Vec<_> = self
            .layout_wrapped_view(id, width, height, 0)
            .into_iter()
            .map(|row| row.chars)
            .collect();
        self.paint_wrapped(id, width, &ranges, focused, None)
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
    ) -> RenderResult {
        self.ensure_view(id);
        self.refresh_cursors();
        let view = self.views.get_mut(&id).unwrap();
        view.wrapped = None;
        view.viewport_width = width;
        view.viewport_height = rows.len();
        view.viewport_version = self.version;
        view.horizontal_scroll = 0;
        view.scroll = rows
            .first()
            .map_or(0, |row| self.rope.char_to_line(row.start));
        let result = self.paint_wrapped(id, width, &rows, focused, selection_override);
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
    ) -> RenderResult {
        let tab_width = self.tab_width();
        let view = &self.views[&id];
        let slice = self.rope.slice(..);
        let cursor_char = view.cursor_char(slice);
        let cursor = if focused {
            ranges.iter().enumerate().find_map(|(y, row)| {
                let at_eof = cursor_char == slice.len_chars()
                    && row.end == cursor_char
                    && slice.char_to_line(row.start) == view.cursor.0;
                if !(row.contains(&cursor_char) || at_eof) {
                    return None;
                }
                let x = visual_width(&slice.slice(row.start..cursor_char).to_string(), tab_width);
                if x >= width {
                    return None;
                }
                Some((u16::try_from(x).ok()?, u16::try_from(y).ok()?))
            })
        } else {
            None
        };
        let source_lines = ranges
            .iter()
            .map(|row| {
                let line = slice.char_to_line(row.start);
                (row.start == slice.line_to_char(line)).then_some(line)
            })
            .collect();
        let jump_labels = view.jump_labels(slice);
        let mut rows = Vec::new();
        let mut hit_positions = Vec::new();
        // Keep syntax queries within each visible run, skipping folded text.
        for run in ranges.chunk_by(|a, b| a.end == b.start) {
            let (painted, hits) = paint_text(
                &self.rope,
                &mut self.language,
                self.readonly,
                tab_width,
                TextPaint {
                    wrapped_rows: Some(run),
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
            cursor,
            scroll: view.scroll,
        }
    }
}
