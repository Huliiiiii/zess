use std::ops::Range;

use serde_json::Value;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use zess_ui::{
    FrameRow, JUMP_LABEL_STYLE, MATCH_STYLE, RowColumns, RowStyle, SELECTION_STYLE, SelectionStyle,
    Span, align_row, diff_width_inside_gutters, skip_columns, spans_width,
};

pub(crate) fn header_style(options: Option<&Value>) -> &str {
    options
        .and_then(|options| options.get("header-style"))
        .and_then(Value::as_str)
        .unwrap_or("ui.heading")
}

pub(crate) fn gutter_width(options: Option<&Value>, digits: usize, width: usize) -> usize {
    if options.and_then(|options| options.get("gutter")) == Some(&Value::Bool(false)) {
        return 0;
    }
    let padding = options
        .and_then(|options| options.get("gutter-left-padding"))
        .and_then(Value::as_u64)
        .unwrap_or(1);
    let padding = usize::try_from(padding).unwrap_or(usize::MAX).min(width);
    digits
        .saturating_add(padding)
        .saturating_add(1)
        .min(width.saturating_sub(1))
}

pub(crate) fn diff_filler_char(options: Option<&Value>) -> char {
    options
        .and_then(|options| options.get("filler-char"))
        .and_then(Value::as_str)
        .and_then(|text| text.chars().next())
        .unwrap_or(' ')
}

pub(crate) fn diff_filler(ch: char, width: usize, change: Option<ChangedLineStyle>) -> Span {
    Span {
        text: std::iter::repeat_n(ch, width).collect(),
        style: change
            .map_or("diff.filler", ChangedLineStyle::body_style)
            .into(),
        base_style: None,
    }
}

pub(crate) fn line_number_text(number: usize, width: usize) -> String {
    let mut text = format!("{number:>digits$} ", digits = width - 1);
    text.truncate(width);
    text
}

#[derive(Clone, Copy, Default)]
pub(crate) enum LineNumbers {
    #[default]
    Absolute,
    Relative(usize),
}

impl LineNumbers {
    pub(crate) fn new(options: Option<&Value>, mode: &str, focused: bool, cursor: usize) -> Self {
        if focused
            && zess_plugin::LineNumberStyle::for_mode(options, mode)
                == zess_plugin::LineNumberStyle::Relative
        {
            Self::Relative(cursor)
        } else {
            Self::Absolute
        }
    }

    pub(crate) fn number(self, line: usize) -> usize {
        self.number_at(line + 1, line)
    }

    pub(crate) fn number_at(self, absolute: usize, position: usize) -> usize {
        match self {
            Self::Relative(cursor) if cursor != position => cursor.abs_diff(position),
            _ => absolute,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ChangedLine {
    Added,
    Deleted,
}

impl ChangedLine {
    pub(crate) fn with_marker(self, marker: Option<HunkMarker>) -> ChangedLineStyle {
        ChangedLineStyle {
            change: self,
            marker: marker.unwrap_or(HunkMarker::Unstaged),
        }
    }

    pub(crate) fn gutter(self) -> Span {
        self.with_marker(None).gutter()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum DiffEmphasis {
    Changed,
    Shared,
}

pub(crate) enum InlineChange<'a> {
    Words(&'a [Range<usize>]),
    Replacement(&'a [Range<usize>]),
    Indentation(Range<usize>),
}

#[derive(Clone, Copy)]
pub(crate) struct ChangedLineStyle {
    change: ChangedLine,
    marker: HunkMarker,
}

impl ChangedLineStyle {
    pub(crate) fn gutter(self) -> Span {
        let style = match (self.change, self.marker) {
            (ChangedLine::Added, HunkMarker::Staged) => "diff.added.gutter.staged",
            (ChangedLine::Deleted, HunkMarker::Staged) => "diff.deleted.gutter.staged",
            (ChangedLine::Added, HunkMarker::Unstaged) => "diff.added.gutter",
            (ChangedLine::Deleted, HunkMarker::Unstaged) => "diff.deleted.gutter",
        };
        Span {
            text: " ".into(),
            style: style.into(),
            base_style: None,
        }
    }

    pub(crate) fn source_emphasis(span: &Span) -> Option<DiffEmphasis> {
        let role = span.base_style.as_deref().unwrap_or(&span.style);
        let shared = role.strip_suffix(".shared");
        let role = shared.unwrap_or(role);
        let role = role.strip_suffix(".staged").unwrap_or(role);
        if !matches!(
            role.strip_suffix(".word").unwrap_or(role),
            "diff.added" | "diff.deleted"
        ) {
            return None;
        }
        // Gutters and editor overlays can inherit the line tint but own their foreground.
        let top = span.style.as_str();
        if matches!(
            top,
            JUMP_LABEL_STYLE | MATCH_STYLE | zess_ui::WRAP_INDICATOR_STYLE
        ) || matches!(top.split('.').next(), Some("added" | "deleted" | "cursor"))
            || SelectionStyle::parse(top).is_some()
        {
            return None;
        }
        Some(if shared.is_some() {
            DiffEmphasis::Shared
        } else {
            DiffEmphasis::Changed
        })
    }

    const fn body_style(self) -> &'static str {
        match (self.change, self.marker) {
            (ChangedLine::Added, HunkMarker::Staged) => "diff.added.staged",
            (ChangedLine::Deleted, HunkMarker::Staged) => "diff.deleted.staged",
            (ChangedLine::Added, HunkMarker::Unstaged) => "diff.added",
            (ChangedLine::Deleted, HunkMarker::Unstaged) => "diff.deleted",
        }
    }

    const fn shared_style(self) -> &'static str {
        match (self.change, self.marker) {
            (ChangedLine::Added, HunkMarker::Staged) => "diff.added.staged.shared",
            (ChangedLine::Deleted, HunkMarker::Staged) => "diff.deleted.staged.shared",
            (ChangedLine::Added, HunkMarker::Unstaged) => "diff.added.shared",
            (ChangedLine::Deleted, HunkMarker::Unstaged) => "diff.deleted.shared",
        }
    }

    const fn word_style(self) -> &'static str {
        match (self.change, self.marker) {
            (ChangedLine::Added, HunkMarker::Staged) => "diff.added.word.staged",
            (ChangedLine::Deleted, HunkMarker::Staged) => "diff.deleted.word.staged",
            (ChangedLine::Added, HunkMarker::Unstaged) => "diff.added.word",
            (ChangedLine::Deleted, HunkMarker::Unstaged) => "diff.deleted.word",
        }
    }

    fn paint_span(self, text: &mut Span, style: &str) {
        match text.style.as_str() {
            "" => text.style = style.into(),
            SELECTION_STYLE if matches!(self.change, ChangedLine::Deleted) => {
                text.style = "diff.deleted.selected".into();
            }
            SELECTION_STYLE | "cursor" => {}
            _ => text.base_style = Some(style.into()),
        }
    }

    pub(crate) fn paint(self, spans: &mut Vec<Span>, width: usize) {
        for text in &mut *spans {
            self.paint_span(text, self.body_style());
        }
        self.pad(spans, width);
    }

    fn pad(self, spans: &mut Vec<Span>, width: usize) {
        let remaining = width.saturating_sub(spans_width(spans));
        if remaining > 0 {
            spans.push(Span {
                text: " ".repeat(remaining),
                style: self.body_style().into(),
                base_style: None,
            });
        }
    }

    pub(crate) fn paint_ranges(
        self,
        spans: &mut Vec<Span>,
        width: usize,
        positions: &[usize],
        inline: &InlineChange<'_>,
    ) {
        let (ranges, rest) = match inline {
            InlineChange::Words(ranges) => (*ranges, self.body_style()),
            InlineChange::Replacement(ranges) => (*ranges, self.shared_style()),
            InlineChange::Indentation(range) => (std::slice::from_ref(range), self.shared_style()),
        };
        paint_source_ranges(spans, positions, ranges, |span, matched| {
            self.paint_span(span, if matched { self.word_style() } else { rest });
        });
        self.pad(spans, width);
    }
}

pub(crate) fn paint_source_ranges(
    spans: &mut Vec<Span>,
    positions: &[usize],
    ranges: &[Range<usize>],
    paint: impl Fn(&mut Span, bool),
) {
    let Some((&first, &last)) = positions.first().zip(positions.last()) else {
        for span in spans {
            paint(span, false);
        }
        return;
    };
    let index = ranges.partition_point(|range| range.end <= first);
    if ranges.get(index).is_none_or(|range| range.start > last) {
        for span in spans {
            paint(span, false);
        }
        return;
    }

    let mut ranges = ranges[index..].iter().peekable();
    let mut column = 0;
    for mut span in std::mem::take(spans) {
        if span.style == zess_ui::WRAP_INDICATOR_STYLE {
            column += spans_width(std::slice::from_ref(&span));
            paint(&mut span, false);
            spans.push(span);
            continue;
        }
        let mut previous = None;
        for grapheme in span.text.graphemes(true) {
            let position = positions[column];
            column += grapheme.width();
            while ranges.peek().is_some_and(|range| range.end <= position) {
                ranges.next();
            }
            let changed = ranges.peek().is_some_and(|range| range.contains(&position));
            if let Some(last) = spans.last_mut().filter(|_| previous == Some(changed)) {
                last.text.push_str(grapheme);
                continue;
            }
            let mut part = Span {
                text: grapheme.into(),
                style: span.style.clone(),
                base_style: span.base_style.clone(),
            };
            paint(&mut part, changed);
            spans.push(part);
            previous = Some(changed);
        }
    }
}

pub(crate) const CHANGE_GUTTER_WIDTH: usize = 2;

pub(crate) fn diff_line_number(text: String, change: Option<ChangedLineStyle>) -> Span {
    let style = match change.map(|style| style.change) {
        Some(ChangedLine::Added) => "added",
        Some(ChangedLine::Deleted) => "deleted",
        None => "linenr",
    };
    Span {
        text,
        style: style.into(),
        base_style: change.map(|change| change.body_style().into()),
    }
}

#[derive(Clone, Copy)]
pub(crate) enum HunkMarker {
    Staged,
    Unstaged,
}

impl HunkMarker {
    pub(crate) fn gutter(self, change: Option<ChangedLine>) -> Span {
        let style = match (self, change) {
            (Self::Staged, Some(ChangedLine::Added)) => "added.marker.staged",
            (Self::Staged, Some(ChangedLine::Deleted)) => "deleted.marker.staged",
            (Self::Unstaged, Some(ChangedLine::Added)) => "added.marker",
            (Self::Unstaged, Some(ChangedLine::Deleted)) => "deleted.marker",
            (_, None) => "linenr",
        };
        Span {
            text: "▊".into(),
            style: style.into(),
            base_style: change.map(|change| change.with_marker(Some(self)).body_style().into()),
        }
    }
}

pub(crate) struct DiffRowLayout {
    edge_gutters: bool,
    change_gutter: bool,
    number_width: usize,
    body_width: usize,
}

impl DiffRowLayout {
    pub(crate) fn new(width: usize, options: Option<&Value>, digits: Option<usize>) -> Self {
        let inside = diff_width_inside_gutters(width);
        let number_width = digits.map_or(0, |digits| gutter_width(options, digits, inside));
        Self {
            edge_gutters: inside != width,
            change_gutter: false,
            number_width,
            body_width: inside - number_width,
        }
    }

    pub(crate) const fn with_change_gutter(mut self) -> Self {
        if self.body_width > CHANGE_GUTTER_WIDTH {
            self.change_gutter = true;
            self.body_width -= CHANGE_GUTTER_WIDTH;
        }
        self
    }

    pub(crate) const fn body_width(&self) -> usize {
        self.body_width
    }

    pub(crate) fn body_start(&self) -> usize {
        usize::from(self.edge_gutters)
            + self.number_width
            + usize::from(self.change_gutter) * CHANGE_GUTTER_WIDTH
    }

    pub(crate) fn render(
        &self,
        mut spans: Vec<Span>,
        fill_style: &str,
        number: Option<usize>,
        change: Option<ChangedLineStyle>,
        horizontal_scroll: usize,
        selected: bool,
    ) -> FrameRow {
        skip_columns(&mut spans, horizontal_scroll);
        let mut spans = align_row(
            spans,
            &[],
            &RowStyle::named(fill_style),
            &RowColumns::default().layout(0, self.body_width),
        );
        if let Some(change) = change {
            change.paint(&mut spans, self.body_width);
        }
        self.decorate(spans, number, change, selected)
    }

    pub(crate) fn decorate(
        &self,
        mut spans: Vec<Span>,
        number: Option<usize>,
        change: Option<ChangedLineStyle>,
        selected: bool,
    ) -> FrameRow {
        if self.number_width > 0 {
            let text = number.map_or_else(
                || " ".repeat(self.number_width),
                |number| line_number_text(number, self.number_width),
            );
            spans.insert(0, diff_line_number(text, change));
        }
        if self.change_gutter {
            let gap = diff_line_number(" ".into(), change);
            let marker = change.map_or_else(|| gap.clone(), |line| line.change.gutter());
            spans.splice(..0, [marker, gap]);
        }
        if self.edge_gutters {
            let marker = |symbol: &str| Span {
                text: if selected { symbol } else { " " }.into(),
                style: if selected { "diff.selection" } else { "" }.into(),
                base_style: None,
            };
            spans.insert(0, marker("▏"));
            spans.push(marker("▕"));
        }
        FrameRow { spans }
    }
}
