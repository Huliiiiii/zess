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

impl Layout<'_> {
    // Track both the source column for the protocol and the screen column for tabs.
    // Helix's formatter assumes ASCII-leading graphemes occupy a single cell, but
    // keycap sequences can occupy two cells in the terminal.
    fn row_starts(
        &self,
        mut pos: usize,
        mut column: usize,
    ) -> impl Iterator<Item = (usize, usize)> {
        let mut x = 0;
        self.slice
            .slice(pos..)
            .graphemes()
            .chain(std::iter::once(self.slice.slice(..0)))
            .filter_map(move |g| {
                let newline = LineEnding::from_rope_slice(&g).is_some();
                let width = source::cell_width(g, x, self.tab_width);
                if (pos == self.cursor || (!newline && g.len_chars() > 0))
                    && x > 0
                    && x + width > self.width
                {
                    x = 0;
                }
                let start = (x == 0).then_some((pos, column));
                if newline {
                    x = 0;
                    column = 0;
                } else {
                    x += source::cell_width(g, x, self.tab_width);
                    column += source::cell_width(g, column, self.tab_width);
                }
                pos += g.len_chars();
                start
            })
    }

    fn rows(
        &self,
        start: (usize, usize),
        anchor: usize,
        vertical: isize,
        follow: bool,
    ) -> Vec<Row> {
        let mut starts = self.row_starts(start.0, start.1).peekable();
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
        view.projected_lines = None;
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
        let ranges = self.layout_wrapped_view(id, width, height, 0);
        let tab_width = self.tab_width();
        let view = &self.views[&id];
        let slice = self.rope.slice(..);
        let cursor_char = view.cursor_char(slice);
        let cursor = if focused {
            ranges.iter().enumerate().find_map(|(y, row)| {
                let row = &row.chars;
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
                let row = &row.chars;
                let line = slice.char_to_line(row.start);
                (row.start == slice.line_to_char(line)).then_some(line)
            })
            .collect();
        let (rows, hit_positions) = paint_text(
            &self.rope,
            &mut self.language,
            self.readonly,
            tab_width,
            TextPaint {
                wrapped_rows: Some(&ranges),
                viewport: PreviewViewport {
                    scroll: view.scroll,
                    width,
                    height,
                    ..PreviewViewport::default()
                },
                selection: Some(&view.selection),
                projected_selection: None,
                focused,
                jump_labels: &view.jump_labels(slice),
            },
        );
        RenderResult {
            hit_positions,
            source_lines,
            rows,
            cursor,
            scroll: view.scroll,
        }
    }
}
