use std::{borrow::Cow, ops::Range};

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::{DisplayCell, JUMP_LABEL_STYLE, MATCH_STYLE, RowLayout, SelectionStyle, Span};

#[cfg(test)]
mod tests;

pub fn fit(text: &str, width: usize) -> String {
    let mut output = String::new();
    let mut used = 0;
    for grapheme in text.graphemes(true) {
        if grapheme.chars().any(char::is_control) {
            continue;
        }
        let size = UnicodeWidthStr::width(grapheme);
        if used + size > width {
            break;
        }
        output.push_str(grapheme);
        used += size;
    }
    output.extend(std::iter::repeat_n(' ', width - used));
    output
}

fn styled_matches(
    text: &str,
    style: &str,
    matches: &[Range<usize>],
    width: usize,
    highlight: Option<&(Range<usize>, &str)>,
) -> (Vec<Span>, usize) {
    let mut spans: Vec<Span> = Vec::new();
    let mut matches = matches.iter().peekable();
    let mut remaining = width;
    for (start, grapheme) in text.grapheme_indices(true) {
        if grapheme.chars().any(char::is_control) {
            continue;
        }
        let size = grapheme.width();
        if size > remaining {
            break;
        }

        while matches.peek().is_some_and(|matched| matched.end <= start) {
            matches.next();
        }
        let overlaps_match = matches
            .peek()
            .is_some_and(|matched| matched.start < start + grapheme.len());
        let style = match highlight {
            Some((range, role)) if range.contains(&start) => *role,
            _ => style,
        };
        let (span_style, base_style) = if overlaps_match {
            (
                MATCH_STYLE,
                if style.is_empty() { None } else { Some(style) },
            )
        } else {
            (style, None)
        };
        if let Some(last) = spans
            .last_mut()
            .filter(|span| span.style == span_style && span.base_style.as_deref() == base_style)
        {
            last.text.push_str(grapheme);
        } else {
            spans.push(Span {
                base_style: base_style.map(str::to_owned),
                text: grapheme.into(),
                style: span_style.into(),
            });
        }
        remaining -= size;
    }
    (spans, remaining)
}

/// Styles matches and fits the result to the requested display width.
pub fn fit_matches(text: &str, style: &str, width: usize, matches: &[Range<usize>]) -> Vec<Span> {
    if matches.is_empty() {
        return vec![Span {
            base_style: None,
            text: fit(text, width),
            style: style.into(),
        }];
    }

    let (mut spans, remaining) = styled_matches(text, style, matches, width, None);
    if remaining > 0 {
        spans.push(Span {
            base_style: None,
            text: " ".repeat(remaining),
            style: style.into(),
        });
    }
    spans
}

fn joined_text<'a>(mut parts: impl Iterator<Item = &'a str>) -> Cow<'a, str> {
    let first = parts.next().unwrap_or_default();
    let Some(second) = parts.next() else {
        return Cow::Borrowed(first);
    };

    // A style change can occur inside a grapheme in ANSI output.
    let mut text = String::with_capacity(first.len() + second.len());
    text.push_str(first);
    text.push_str(second);
    text.extend(parts);
    Cow::Owned(text)
}

fn printable_ascii_width<'a>(mut parts: impl Iterator<Item = &'a str>) -> Option<usize> {
    parts.try_fold(0, |width, text| {
        text.bytes()
            .all(|byte| matches!(byte, b' '..=b'~'))
            .then_some(width + text.len())
    })
}

/// Returns the byte length and display width of the longest prefix that fits.
/// A grapheme may cross part boundaries.
pub fn fitting_prefix<'a>(
    parts: impl Iterator<Item = &'a str> + Clone,
    width: usize,
) -> (usize, usize) {
    if width == 0 {
        return (0, 0);
    }
    if let Some(length) = printable_ascii_width(parts.clone()) {
        let size = width.min(length);
        return (size, size);
    }
    let text = joined_text(parts);
    let mut bytes = 0;
    let mut cells = 0;
    for grapheme in text.graphemes(true) {
        let size = UnicodeWidthStr::width(grapheme);
        if cells + size > width {
            break;
        }
        bytes += grapheme.len();
        cells += size;
    }
    (bytes, cells)
}

pub fn spans_width(spans: &[Span]) -> usize {
    fitting_prefix(spans.iter().map(|span| span.text.as_str()), usize::MAX).1
}

fn clip_row(mut spans: Vec<Span>, width: usize, fill_style: &str) -> Vec<Span> {
    if width == 0 {
        return Vec::new();
    }
    let (mut bytes, cells) = fitting_prefix(spans.iter().map(|span| span.text.as_str()), width);
    let padding = width - cells;
    for (index, span) in spans.iter_mut().enumerate() {
        if bytes < span.text.len() {
            span.text.truncate(bytes);
            span.text.extend(std::iter::repeat_n(' ', padding));
            let count = index + usize::from(!span.text.is_empty());
            spans.truncate(count);
            return spans;
        }
        bytes -= span.text.len();
    }
    if padding > 0 {
        spans.push(Span {
            base_style: None,
            text: " ".repeat(padding),
            style: fill_style.into(),
        });
    }
    spans
}

pub fn clip_spans(spans: Vec<Span>, width: usize) -> Vec<Span> {
    clip_row(spans, width, "")
}

pub enum RowStyle<'a> {
    Plain(&'a str),
    Selected(Cow<'a, str>),
}

impl<'a> RowStyle<'a> {
    pub fn named(role: &'a str) -> Self {
        if SelectionStyle::parse(role).is_some() {
            Self::Selected(Cow::Borrowed(role))
        } else {
            Self::Plain(role)
        }
    }

    pub fn selected(role: &str) -> Self {
        Self::Selected(Cow::Owned(SelectionStyle::scoped_role(role)))
    }

    /// Apply a semantic role to a byte range before matching and replacing jump columns.
    pub fn item_label_with_style(
        &self,
        row: &crate::DisplayRow,
        jump: Option<&crate::ItemJump>,
        range: Range<usize>,
        role: &str,
    ) -> Vec<Span> {
        let style = match self {
            Self::Selected(_) => RowStyle::selected(role),
            Self::Plain(_) => RowStyle::Plain(role),
        };
        render_label(row, self, jump, Some((range, style.name())))
    }

    fn name(&self) -> &str {
        match self {
            Self::Plain(role) => role,
            Self::Selected(role) => role,
        }
    }

    fn apply(&self, span: &Span) -> Span {
        if let Self::Selected(role) = self
            && span.style == MATCH_STYLE
        {
            return Span {
                base_style: Some(span.base_style.as_ref().map_or_else(
                    || role.to_string(),
                    |base| SelectionStyle::scoped_role(base),
                )),
                text: span.text.clone(),
                style: span.style.clone(),
            };
        }
        Span {
            base_style: span.base_style.clone(),
            text: span.text.clone(),
            style: match self {
                _ if span.style.is_empty() => self.name().into(),
                Self::Selected(_) => SelectionStyle::scoped_role(&span.style),
                Self::Plain(_) => span.style.clone(),
            },
        }
    }
}

pub fn align_row(
    spans: Vec<Span>,
    cells: &[DisplayCell],
    style: &RowStyle<'_>,
    layout: &RowLayout<'_>,
) -> Vec<Span> {
    let mut spans = clip_row(spans, layout.text_width(), style.name());
    for (index, width) in layout.cell_widths().iter().enumerate() {
        let cell = cells
            .get(index)
            .map_or_default(|cell| cell.spans.as_slice());
        let used = spans_width(cell);
        spans.push(Span {
            base_style: None,
            text: " ".repeat(layout.gap() + width.saturating_sub(used)),
            style: style.name().into(),
        });
        spans.extend(cell.iter().map(|span| style.apply(span)));
    }
    spans
}

fn skipped_prefix(text: &str, mut skip: usize) -> (usize, usize) {
    let mut bytes = 0;
    let mut padding = 0;
    for (index, grapheme) in text.grapheme_indices(true) {
        if skip == 0 {
            break;
        }
        let cells = if grapheme.starts_with(char::is_control) {
            0
        } else {
            UnicodeWidthStr::width(grapheme)
        };
        padding = cells.saturating_sub(skip);
        skip = skip.saturating_sub(cells);
        bytes = index + grapheme.len();
    }
    (bytes, padding)
}

pub fn skip_columns(spans: &mut [Span], skip: usize) {
    if skip == 0 {
        return;
    }
    let (mut bytes, padding) = if let [span] = spans {
        skipped_prefix(&span.text, skip)
    } else {
        let parts = spans.iter().map(|span| span.text.as_str());
        if let Some(length) = printable_ascii_width(parts.clone()) {
            (skip.min(length), 0)
        } else {
            let text = joined_text(parts);
            skipped_prefix(&text, skip)
        }
    };
    for span in spans {
        let len = span.text.len();
        if bytes <= len {
            span.text.replace_range(..bytes, &" ".repeat(padding));
            break;
        }
        bytes -= len;
        span.text.clear();
    }
}

pub fn item_label(
    row: &crate::DisplayRow,
    style: &RowStyle<'_>,
    jump: Option<&crate::ItemJump>,
) -> Vec<Span> {
    if let Some(highlight) = &row.highlight
        && row.text.get(highlight.range.clone()).is_some()
    {
        style.item_label_with_style(row, jump, highlight.range.clone(), &highlight.style)
    } else {
        render_label(row, style, jump, None)
    }
}

fn render_label(
    row: &crate::DisplayRow,
    style: &RowStyle<'_>,
    jump: Option<&crate::ItemJump>,
    highlight: Option<(Range<usize>, &str)>,
) -> Vec<Span> {
    let label = jump.and_then(|jump| jump.label(&row.id));
    let mut spans = Vec::new();
    let mut indent = "  ".repeat(row.depth.min(30));
    if !row.prefix.is_empty() {
        if !indent.is_empty() {
            spans.push(Span {
                base_style: None,
                text: std::mem::take(&mut indent),
                style: style.name().into(),
            });
        }
        spans.extend(row.prefix.iter().map(|span| style.apply(span)));
    }
    if highlight.is_none() && row.matches.is_empty() && label.is_none() {
        indent.push_str(&row.text);
        spans.push(Span {
            base_style: None,
            text: indent,
            style: style.name().into(),
        });
        return spans;
    }

    if !indent.is_empty() || label.is_some() {
        spans.push(Span {
            base_style: None,
            text: indent,
            style: style.name().into(),
        });
    }
    let skip = if let Some(label) = label {
        spans.push(Span {
            base_style: None,
            text: label,
            style: JUMP_LABEL_STYLE.into(),
        });
        2
    } else {
        0
    };
    let start = spans.len();
    if !row.matches.is_empty() {
        let (text, _) = styled_matches(
            &row.text,
            style.name(),
            &row.matches,
            usize::MAX,
            highlight.as_ref(),
        );
        spans.extend(text);
    } else if let Some((range, role)) = highlight {
        let Range { start, end } = range;
        for (text, role) in [
            (&row.text[..start], style.name()),
            (&row.text[start..end], role),
            (&row.text[end..], style.name()),
        ] {
            if !text.is_empty() {
                spans.push(Span {
                    base_style: None,
                    text: text.into(),
                    style: role.into(),
                });
            }
        }
    } else {
        spans.push(Span {
            base_style: None,
            text: row.text.clone(),
            style: style.name().into(),
        });
    }
    skip_columns(&mut spans[start..], skip);
    spans
}
