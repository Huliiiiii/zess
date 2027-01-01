use std::borrow::Cow;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use zess_protocol::{TextRange, ViewSelection, VisibleTextLine};
use zess_ui::{FrameRow, SELECTION_STYLE, Span, WRAP_INDICATOR_STYLE, fit};

use crate::presentation::LineNumbers;

#[cfg(test)]
mod tests;

pub(super) struct TextViewport<'a> {
    pub width: usize,
    pub height: usize,
    pub gutter: usize,
    pub numbers: LineNumbers,
    pub horizontal_scroll: usize,
    pub tab_width: usize,
    pub wrap_indicator: Option<&'a str>,
    pub selection: Option<&'a ViewSelection>,
    pub mode: &'a str,
    pub focused: bool,
    pub readonly: bool,
}

const fn cursor_at(range: &TextRange, start: usize, end: usize, insert: bool) -> bool {
    if !insert && range.head > range.anchor {
        start < range.head && range.head <= end
    } else {
        start == range.head
    }
}

fn glyph_width(grapheme: &str, column: usize, tab_width: usize) -> usize {
    if grapheme == "\t" {
        tab_width - column % tab_width
    } else {
        UnicodeWidthStr::width(grapheme).max(1)
    }
}

fn visible_glyph(
    grapheme: &str,
    cells: usize,
    visible: usize,
    wrapped_preview: bool,
) -> Cow<'_, str> {
    if cells != visible || grapheme == "\t" {
        return " ".repeat(visible).into();
    }
    if !wrapped_preview && UnicodeWidthStr::width(grapheme) == 0 {
        return " ".into();
    }
    if grapheme.chars().any(char::is_control) {
        return grapheme
            .chars()
            .map(|ch| match ch {
                '\0'..='\u{1f}' => char::from_u32(0x2400 + ch as u32).unwrap(),
                '\u{7f}' => '\u{2421}',
                ch if ch.is_control() => '\u{fffd}',
                ch => ch,
            })
            .collect::<String>()
            .into();
    }
    grapheme.into()
}

fn append(row: &mut FrameRow, text: &str, style: &str, base_style: Option<&str>) {
    if let Some(last) = row
        .spans
        .last_mut()
        .filter(|span| span.style == style && span.base_style.as_deref() == base_style)
    {
        last.text.push_str(text);
    } else {
        row.spans.push(Span {
            text: text.to_owned(),
            style: style.to_owned(),
            base_style: base_style.map(str::to_owned),
        });
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "The grapheme pass tracks source positions through clipping and wrapping so highlights, selection, and the cursor land on the rendered cells."
)]
pub(super) fn render(
    lines: &[VisibleTextLine],
    viewport: &TextViewport<'_>,
) -> (Vec<FrameRow>, Option<(u16, u16)>) {
    let width = viewport.width.saturating_sub(viewport.gutter);
    let mut rows = Vec::new();
    let mut cursor = None;
    if width == 0 || viewport.height == 0 {
        return (rows, cursor);
    }
    let (ranges, primary) = match viewport.selection {
        Some(ViewSelection::Text { ranges, primary }) => (ranges.as_slice(), *primary),
        _ => (&[][..], 0),
    };
    let tab_width = viewport.tab_width.max(1);
    let soft_wrap = viewport.wrap_indicator.is_some();
    let wrapped_preview = soft_wrap && viewport.readonly;
    let left = if soft_wrap {
        0
    } else {
        viewport.horizontal_scroll
    };
    let right = left.saturating_add(width);
    let indicator = viewport.wrap_indicator.unwrap_or_default();
    let indicator_width = zess_text::wrap_indicator_width(indicator, width);
    let continuation = || {
        if indicator_width > 0 {
            super::row(indicator.to_owned(), WRAP_INDICATOR_STYLE)
        } else {
            FrameRow::default()
        }
    };

    for line in lines {
        if rows.len() == viewport.height {
            break;
        }
        let first_row = rows.len();
        let wrapped = soft_wrap && line.first_column > 0;
        rows.push(if wrapped {
            continuation()
        } else {
            FrameRow::default()
        });
        let mut primary_line = false;
        let mut locate_cursor = |position, end, column, row| {
            if ranges
                .get(primary)
                .is_some_and(|range| cursor_at(range, position, end, viewport.mode == "insert"))
            {
                primary_line = true;
                if viewport.focused && (left..right).contains(&column) {
                    cursor = u16::try_from(column - left + viewport.gutter)
                        .ok()
                        .zip(u16::try_from(row).ok());
                }
            }
        };
        let mut column = if wrapped {
            indicator_width
        } else {
            line.first_column
        };
        if !wrapped && column > left {
            append(
                &mut rows[first_row],
                &" ".repeat((column - left).min(width)),
                "",
                None,
            );
        }
        let content = line.text.lines().next().unwrap_or_default();
        let mut position = line.first_char;
        let mut highlights = line.highlights.as_slice();
        let mut rendered_end = true;
        for grapheme in content.graphemes(true) {
            let end = position + grapheme.chars().count();
            let mut cells = glyph_width(grapheme, column, tab_width);
            if soft_wrap && position != line.first_char && cells > width.saturating_sub(column) {
                if rows.len() == viewport.height {
                    rendered_end = false;
                    break;
                }
                rows.push(continuation());
                column = indicator_width;
                cells = glyph_width(grapheme, column, tab_width);
            }
            locate_cursor(position, end, column, rows.len() - 1);
            let visible = column
                .saturating_add(cells)
                .min(right)
                .saturating_sub(column.max(left));
            if visible > 0 {
                while highlights
                    .first()
                    .is_some_and(|scope| scope.end <= position)
                {
                    highlights = &highlights[1..];
                }
                let syntax = highlights
                    .first()
                    .filter(|scope| scope.start <= position)
                    .map_or("", |scope| scope.style.as_str());
                let mut overlay = None;
                let i = ranges.partition_point(|range| {
                    range.head.max(range.anchor) <= position
                        && range.head.min(range.anchor) < position
                });
                if let Some(range) = ranges.get(i) {
                    let selected = range.head.min(range.anchor) <= position
                        && position < range.head.max(range.anchor);
                    if viewport.focused && i != primary && cursor_at(range, position, end, false) {
                        overlay = Some("cursor");
                    } else if (viewport.focused || !viewport.readonly) && selected {
                        overlay = Some(SELECTION_STYLE);
                    }
                }
                let (style, base_style) = overlay.map_or((syntax, None), |style| {
                    (style, (!syntax.is_empty()).then_some(syntax))
                });
                let value = visible_glyph(grapheme, cells, visible, wrapped_preview);
                append(rows.last_mut().unwrap(), &value, style, base_style);
            }
            position = end;
            column = column.saturating_add(cells);
        }
        if rendered_end && line.end_of_line {
            let end = position + line.text[content.len()..].chars().count();
            locate_cursor(position, end, column, rows.len() - 1);
        }
        if viewport.gutter > 0 {
            let number = viewport.numbers.number(line.line);
            let digits = viewport.gutter - 1;
            for (index, row) in rows[first_row..].iter_mut().enumerate() {
                let text = if index == 0 && !wrapped {
                    format!("{number:>digits$} ")
                } else {
                    String::new()
                };
                row.spans.insert(
                    0,
                    Span {
                        text: fit(&text, viewport.gutter),
                        style: if viewport.focused && primary_line {
                            "linenr.current"
                        } else {
                            "linenr"
                        }
                        .into(),
                        base_style: None,
                    },
                );
            }
        }
    }
    (rows, cursor)
}
