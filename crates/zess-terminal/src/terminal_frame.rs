use std::{
    borrow::Cow, cell::RefCell, collections::HashMap, fmt::Write as _, io::Write, ops::Range,
};

use anyhow::{Context, Result};
use crossterm::{
    SynchronizedUpdate,
    cursor::{Hide, MoveTo, SetCursorStyle, Show},
    event::{Event, KeyCode, KeyEventKind, MouseEventKind},
    queue,
    style::{Colored, Print, ResetColor, SetBackgroundColor},
    terminal::{Clear, ClearType},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use zess_error::ErrorReport;
use zess_protocol::SessionStatus;
use zess_ui::{CursorShape, Frame, FrameRow, Span, StyleAttribute, TextStyle, fitting_prefix};

use crate::{presentation::ChangedLineStyle, style};

const BLOCK_CURSOR_STYLE: &str = "cursor.primary";

pub(super) fn sanitize(text: &str) -> Cow<'_, str> {
    if !text.chars().any(char::is_control) {
        return Cow::Borrowed(text);
    }
    let mut escaped = String::with_capacity(text.len());

    for character in text.chars() {
        match character {
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            '\u{1b}' => escaped.push_str("\\x1b"),
            character if character.is_control() => {
                write!(escaped, "\\u{{{:x}}}", character as u32).unwrap();
            }
            character => escaped.push(character),
        }
    }

    Cow::Owned(escaped)
}

pub(super) struct TerminalRow<'a> {
    spans: &'a [Span],
    text: Vec<Cow<'a, str>>,
    styles: &'a HashMap<String, TextStyle>,
    contrast: &'a RefCell<style::DiffContrast>,
}

impl<'a> TerminalRow<'a> {
    pub(super) fn new(
        row: Option<&'a FrameRow>,
        styles: &'a HashMap<String, TextStyle>,
        contrast: &'a RefCell<style::DiffContrast>,
    ) -> Self {
        let spans = row.map_or(&[][..], |row| row.spans.as_slice());
        let text = spans.iter().map(|span| sanitize(&span.text)).collect();
        Self {
            spans,
            text,
            styles,
            contrast,
        }
    }

    pub(super) fn style(&self, span: &Span) -> TextStyle {
        if span.style == BLOCK_CURSOR_STYLE && Colored::ansi_color_disabled_memoized() {
            return TextStyle {
                attributes: vec![StyleAttribute::Reverse],
                ..TextStyle::default()
            };
        }
        let resolve = |role: &str| style::resolve_in(role, self.styles);
        let mut base = self
            .styles
            .get("ui.background")
            .cloned()
            .unwrap_or_default();
        let overlay = resolve(&span.style);
        let has_line_background = if let Some(role) = span.base_style.as_deref() {
            let layer = resolve(role);
            base = base.patch(&layer);
            overlay.background.is_none() && layer.background.is_some()
        } else {
            overlay.background.is_some()
        };
        let mut resolved = base.patch(&overlay);
        if has_line_background && ChangedLineStyle::is_source(span) {
            self.contrast.borrow_mut().apply(&mut resolved);
        }
        resolved
    }

    fn same_style(&self, span: &Span, previous: &Self, old_span: &Span, same_styles: bool) -> bool {
        let same_roles = span.style == old_span.style && span.base_style == old_span.base_style;
        if same_styles && same_roles {
            return true;
        }
        self.style(span) == previous.style(old_span)
    }

    fn unchanged_prefix(&self, previous: &Self, width: u16, same_styles: bool) -> (usize, u16) {
        let mut shared_bytes = 0;
        for ((span, text), (old_span, old_text)) in self
            .spans
            .iter()
            .zip(&self.text)
            .zip(previous.spans.iter().zip(&previous.text))
        {
            if !self.same_style(span, previous, old_span, same_styles) {
                break;
            }
            if text == old_text {
                shared_bytes += text.len();
                continue;
            }
            shared_bytes += text
                .bytes()
                .zip(old_text.bytes())
                .take_while(|(a, b)| a == b)
                .count();
            break;
        }
        if shared_bytes == 0 {
            return (0, 0);
        }
        if self
            .text
            .iter()
            .chain(&previous.text)
            .all(|part| part.is_ascii())
        {
            let columns = shared_bytes.min(usize::from(width));
            return (
                columns,
                u16::try_from(columns).expect("the fitted prefix fits the terminal width"),
            );
        }

        let current = self.text.concat();
        let previous = previous.text.concat();
        let mut current = current.graphemes(true);
        let mut previous = previous.graphemes(true);
        let mut bytes = 0;
        let mut columns = 0;
        loop {
            let current = current.next();
            let previous = previous.next();
            // A standalone zero-width grapheme can affect its preceding cell.
            if current
                .into_iter()
                .chain(previous)
                .any(|text| text.width() == 0)
            {
                return (0, 0);
            }
            let (Some(current), Some(previous)) = (current, previous) else {
                break;
            };
            let size = current.width();
            if current != previous
                || bytes + current.len() > shared_bytes
                || columns + size > usize::from(width)
            {
                break;
            }
            bytes += current.len();
            columns += size;
        }
        (
            bytes,
            u16::try_from(columns).expect("the fitted prefix fits the terminal width"),
        )
    }

    pub(super) fn fitted(&self, width: u16) -> (usize, usize) {
        fitting_prefix(
            self.text.iter().map(std::convert::AsRef::as_ref),
            usize::from(width),
        )
    }

    fn unchanged_suffix(
        &self,
        previous: &Self,
        end: usize,
        old_end: usize,
        same_styles: bool,
    ) -> usize {
        if self.text.iter().map(|part| part.len()).sum::<usize>() != end
            || previous.text.iter().map(|part| part.len()).sum::<usize>() != old_end
        {
            return end;
        }

        // Composed panes retain their own spans. Equal trailing spans in rows of
        // equal visible width occupy the same columns.
        let mut shared = 0;
        for ((span, text), (old_span, old_text)) in self
            .spans
            .iter()
            .zip(&self.text)
            .rev()
            .zip(previous.spans.iter().zip(&previous.text).rev())
        {
            if text != old_text || !self.same_style(span, previous, old_span, same_styles) {
                break;
            }
            shared += text.len();
        }
        if shared == 0 {
            return end;
        }

        // A style boundary can split a grapheme, and a zero-width grapheme
        // needs its preceding cell to survive any update there.
        let at_cell_start = |parts: &[Cow<'_, str>], offset| {
            parts.iter().all(|part| part.is_ascii())
                || parts
                    .concat()
                    .grapheme_indices(true)
                    .any(|(index, grapheme)| index == offset && grapheme.width() != 0)
        };
        let start = end - shared;
        if at_cell_start(&self.text, start) && at_cell_start(&previous.text, old_end - shared) {
            start
        } else {
            end
        }
    }

    pub(super) fn write(&self, stdout: &mut impl Write, bytes: Range<usize>) -> Result<()> {
        let mut start = 0;
        for (span, text) in self.spans.iter().zip(&self.text) {
            if start >= bytes.end {
                break;
            }
            let end = start + text.len();
            let visible_start = start.max(bytes.start);
            let visible_end = end.min(bytes.end);
            if visible_start < visible_end {
                let span_start = visible_start - start;
                let span_end = visible_end - start;
                style::apply(stdout, &self.style(span))?;
                queue!(stdout, Print(&text[span_start..span_end]))?;
            }
            start = end;
        }
        queue!(stdout, ResetColor)?;
        Ok(())
    }
}

/// Incrementally presents rows within a fixed terminal area starting at the top left.
#[derive(Default)]
pub struct TerminalRows {
    size: (u16, u16),
    rows: Vec<FrameRow>,
    styles: HashMap<String, TextStyle>,
    contrast: style::DiffContrast,
    encoded: Vec<u8>,
}

impl TerminalRows {
    fn publish(
        &mut self,
        stdout: &mut impl Write,
        draw: impl FnOnce(&mut Self, &mut dyn Write) -> Result<()>,
    ) -> Result<()> {
        // Legacy consoles execute cursor and style changes directly through WinAPI.
        #[cfg(windows)]
        if !crossterm::ansi_support::supports_ansi() {
            return stdout.sync_update(|writer| draw(self, writer))?;
        }

        // Finish encoding before the terminal can see even the start of the update.
        let mut encoded = std::mem::take(&mut self.encoded);
        encoded.clear();
        encoded.sync_update(|writer| draw(self, writer))??;
        stdout.write_all(&encoded)?;
        stdout.flush()?;
        self.encoded = encoded;
        Ok(())
    }

    fn write(
        &mut self,
        stdout: &mut impl Write,
        rows: Vec<FrameRow>,
        styles: &HashMap<String, TextStyle>,
        (width, height): (u16, u16),
    ) -> Result<()> {
        let same_size = self.size == (width, height);
        let same_styles = same_size && self.styles == *styles;
        let contrast = RefCell::new(if same_styles {
            std::mem::take(&mut self.contrast)
        } else {
            style::DiffContrast::default()
        });
        let background = styles
            .get("ui.background")
            .and_then(|style| style.background);
        let previous_background = self
            .styles
            .get("ui.background")
            .and_then(|style| style.background);
        let background_changed = background != previous_background;

        for row in 0..height {
            let current_row = rows.get(usize::from(row));
            let old_row = self.rows.get(usize::from(row));
            if same_styles && current_row == old_row {
                continue;
            }

            let current = TerminalRow::new(current_row, styles, &contrast);
            let (end, columns) = current.fitted(width);
            let (start, column, end, repaint_tail) = if same_size {
                let old = TerminalRow::new(old_row, &self.styles, &contrast);
                let (start, column) = current.unchanged_prefix(&old, width, same_styles);
                let (old_end, old_columns) = old.fitted(width);
                let end = if columns == old_columns && start < end {
                    current.unchanged_suffix(&old, end, old_end, same_styles)
                } else {
                    end
                };
                let repaint_tail = columns < old_columns || background_changed;
                if start >= end && (!repaint_tail || columns == usize::from(width)) {
                    continue;
                }
                (start, column, end, repaint_tail)
            } else {
                (0, 0, end, background.is_some())
            };

            queue!(stdout, MoveTo(column, row))?;
            if !same_size {
                queue!(stdout, ResetColor, Clear(ClearType::CurrentLine))?;
            }
            current.write(stdout, start..end)?;
            if repaint_tail && columns < usize::from(width) {
                queue!(
                    stdout,
                    MoveTo(
                        u16::try_from(columns).expect("the fitted prefix fits the terminal width"),
                        row
                    )
                )?;
                if let Some(color) = background {
                    queue!(
                        stdout,
                        SetBackgroundColor(style::color(color)),
                        Print(" ".repeat(usize::from(width) - columns)),
                        ResetColor
                    )?;
                } else {
                    queue!(stdout, Clear(ClearType::UntilNewLine))?;
                }
            }
        }

        self.size = (width, height);
        self.rows = rows;
        self.styles.clone_from(styles);
        self.contrast = contrast.into_inner();
        Ok(())
    }

    /// Presents a complete terminal screen using row styles.
    pub fn present(
        &mut self,
        stdout: &mut impl Write,
        rows: &[FrameRow],
        styles: &HashMap<String, TextStyle>,
        size: (u16, u16),
    ) -> Result<()> {
        if self.size == size && self.rows == rows && self.styles == *styles {
            return Ok(());
        }

        let mut previous = std::mem::take(self);
        previous
            .publish(stdout, |body, mut writer| {
                body.write(&mut writer, rows.to_vec(), styles, size)
            })
            .context("flush terminal rows")?;
        *self = previous;
        Ok(())
    }
}

pub(super) fn clip_to_width(text: &str, maximum: usize) -> (&str, usize) {
    let (bytes, columns) = fitting_prefix(std::iter::once(text), maximum);
    (&text[..bytes], columns)
}

const ERROR_CAUSE_PREFIX: &str = "↳ ";

fn wrap_error_line(rows: &mut Vec<String>, mut remaining: &str, width: usize) {
    loop {
        let (visible, _) = clip_to_width(remaining, width);
        if visible.is_empty() && !remaining.is_empty() {
            rows.push("�".into());
            let grapheme = remaining.graphemes(true).next().unwrap();
            remaining = &remaining[grapheme.len()..];
        } else {
            rows.push(visible.to_owned());
            remaining = &remaining[visible.len()..];
        }
        if remaining.is_empty() {
            break;
        }
    }
}

pub(super) fn wrapped_error_rows(
    errors: &[ErrorReport],
    width: usize,
    limit: Option<usize>,
) -> Vec<String> {
    if width == 0 || limit == Some(0) {
        return Vec::new();
    }
    let mut rows = Vec::new();
    let mut root_start = 0;
    let reports = errors.iter().flat_map(|error| {
        std::iter::successors(Some(error), |report| report.source.as_deref()).enumerate()
    });
    for (depth, report) in reports {
        root_start = rows.len();
        let mut lines = report.message.lines();
        let first = sanitize(lines.next().unwrap_or_default());
        let first = if depth > 0 && width > ERROR_CAUSE_PREFIX.width() {
            Cow::Owned(format!("{ERROR_CAUSE_PREFIX}{first}"))
        } else {
            first
        };
        wrap_error_line(&mut rows, &first, width);
        for line in lines {
            wrap_error_line(&mut rows, &sanitize(line), width);
        }
    }
    // A very short overlay may only have room for the context and root cause.
    match limit {
        Some(1) if rows.len() > 1 => vec![std::mem::take(&mut rows[root_start])],
        Some(2) if rows.len() > 2 && root_start > 0 => {
            vec![
                std::mem::take(&mut rows[0]),
                std::mem::take(&mut rows[root_start]),
            ]
        }
        _ => rows,
    }
}

struct ErrorPages {
    rows: Vec<String>,
    page_size: usize,
    start: usize,
}

impl ErrorPages {
    fn target(&self, key: KeyCode) -> Option<usize> {
        match key {
            KeyCode::PageUp => self.start.checked_sub(self.page_size),
            KeyCode::PageDown => {
                let next = self.start + self.page_size;
                (next < self.rows.len()).then_some(next)
            }
            _ => None,
        }
    }

    fn visible(&self, width: usize) -> Vec<String> {
        let end = (self.start + self.page_size).min(self.rows.len());
        let mut rows = self.rows[self.start..end].to_vec();
        let hint = match (self.target(KeyCode::PageUp), self.target(KeyCode::PageDown)) {
            (None, _) => "… [PgDn]",
            (_, None) => "… [PgUp]",
            _ => "… [PgUp]/[PgDn]",
        };
        rows.push(clip_to_width(hint, width).0.to_owned());
        rows
    }
}

#[derive(PartialEq)]
struct TerminalFooter {
    left: String,
    right: Option<(u16, String)>,
    style: Option<TextStyle>,
}

impl TerminalFooter {
    fn new(frame: &Frame, width: u16, on_prompt: bool, notice: Option<&str>) -> Self {
        let style = frame.styles.get("status").cloned();
        if let Some(notice) = notice {
            return Self {
                left: clip_to_width(&sanitize(notice), usize::from(width))
                    .0
                    .to_owned(),
                right: None,
                style,
            };
        }

        let prompt = sanitize(&frame.prompt);
        if on_prompt {
            return Self {
                left: clip_to_width(&prompt, usize::from(width.saturating_sub(1)))
                    .0
                    .to_owned(),
                right: None,
                style,
            };
        }

        let (pending, pending_width) = clip_to_width(&prompt, usize::from(width));
        let right = (pending_width > 0).then(|| {
            (
                width
                    - u16::try_from(pending_width)
                        .expect("the clipped prompt fits the terminal width"),
                pending.to_owned(),
            )
        });
        let message_width = right
            .as_ref()
            .map_or(width, |(column, _)| column.saturating_sub(1));
        Self {
            left: clip_to_width(&sanitize(&frame.status), usize::from(message_width))
                .0
                .to_owned(),
            right,
            style,
        }
    }

    fn write(&self, stdout: &mut impl Write, width: u16, row: u16) -> Result<()> {
        queue!(
            stdout,
            MoveTo(0, row),
            ResetColor,
            Clear(ClearType::CurrentLine)
        )?;
        if let Some(style) = &self.style {
            style::apply(stdout, style)?;
        }
        queue!(stdout, Print(&self.left))?;
        if self.style.is_some() {
            let end = self.right.as_ref().map_or(width, |(column, _)| *column);
            let padding = usize::from(end) - clip_to_width(&self.left, usize::from(end)).1;
            queue!(stdout, Print(" ".repeat(padding)))?;
        }
        if let Some((column, pending)) = &self.right {
            queue!(stdout, MoveTo(*column, row), Print(pending))?;
        }
        if self.style.is_some() {
            queue!(stdout, ResetColor)?;
        }
        Ok(())
    }
}

pub(super) struct PresentedFrame {
    error_rows: std::ops::Range<u16>,
    error_pages: Option<ErrorPages>,
    size: (u16, u16),
    body: TerminalRows,
    footer: TerminalFooter,
}

impl PresentedFrame {
    pub(super) fn handle_error_input(&mut self, event: &Event) -> bool {
        let key = match event {
            Event::Mouse(mouse) => {
                return matches!(mouse.kind, MouseEventKind::Down(_))
                    && self.error_rows.contains(&mouse.row);
            }
            Event::Key(key) if key.kind != KeyEventKind::Release && key.modifiers.is_empty() => {
                key.code
            }
            _ => return false,
        };

        let Some(pages) = &mut self.error_pages else {
            return false;
        };
        let Some(start) = pages.target(key) else {
            return false;
        };
        pages.start = start;
        true
    }
}

const MAX_ERROR_ROWS: u16 = 6;

fn paint_block_cursor(row: &mut FrameRow, column: usize, width: usize) {
    for span in &mut row.spans {
        if let Cow::Owned(text) = sanitize(&span.text) {
            span.text = text;
        }
    }
    let text: String = row.spans.iter().map(|span| span.text.as_str()).collect();
    let (prefix, cells) = clip_to_width(&text, column);
    let glyph = text[prefix.len()..].graphemes(true).next();
    let cursor = |glyph: &str| Span {
        text: glyph.into(),
        style: BLOCK_CURSOR_STYLE.into(),
        base_style: None,
    };
    let Some(glyph) = glyph.filter(|glyph| cells + glyph.width() <= width) else {
        row.spans = zess_ui::clip_spans(std::mem::take(&mut row.spans), column);
        row.spans.push(cursor(" "));
        return;
    };

    // A single grapheme can span multiple syntax or diff styles.
    let mut split_at = |mut byte: usize| {
        for (index, span) in row.spans.iter_mut().enumerate() {
            if byte == 0 {
                return index;
            }
            if byte < span.text.len() {
                let tail = Span {
                    text: span.text.split_off(byte),
                    style: span.style.clone(),
                    base_style: span.base_style.clone(),
                };
                row.spans.insert(index + 1, tail);
                return index + 1;
            }
            byte -= span.text.len();
        }
        row.spans.len()
    };
    let first = split_at(prefix.len());
    let end = split_at(prefix.len() + glyph.len());
    row.spans.splice(first..end, [cursor(glyph)]);
}

#[expect(
    clippy::too_many_lines,
    reason = "The terminal diff uses the same error and footer geometry to clear obsolete rows, redraw changed rows, and decide whether the cursor is visible."
)]
pub(super) fn render(
    stdout: &mut impl Write,
    frame: &Frame,
    width: u16,
    height: u16,
    notice: Option<&SessionStatus>,
    presented: &mut Option<PresentedFrame>,
) -> Result<()> {
    let mut previous = presented.take().filter(|old| old.size == (width, height));
    let mut body = previous
        .as_mut()
        .map_or_default(|old| std::mem::take(&mut old.body));
    let on_prompt = frame
        .cursor
        .is_some_and(|(_, y)| y == frame.height.saturating_sub(1));
    let body_height = height.saturating_sub(1);
    let accompanying = notice
        .filter(|status| !status.message.is_empty() && status.message != frame.status)
        .map(|status| status.message.as_str());
    let (footer_notice, errors) = match notice {
        Some(status) if status.errors.is_empty() => (Some(status.message.as_str()), None),
        Some(status) => {
            let errors = status.errors.as_slice();
            let compact = if let [error] = errors
                && !on_prompt
                && accompanying.is_none()
                && error.source.is_none()
                && !error.message.contains('\n')
            {
                let message = sanitize(&error.message);
                (clip_to_width(&message, usize::from(width)).0.len() == message.len())
                    .then_some(error.message.as_str())
            } else {
                None
            };
            if let Some(message) = compact {
                (Some(message), None)
            } else if body_height > 0 && width > 0 {
                (None, Some(errors))
            } else if on_prompt {
                (None, None)
            } else {
                let root =
                    std::iter::successors(errors.last(), |report| report.source.as_deref()).last();
                (root.and_then(|error| error.message.lines().next()), None)
            }
        }
        None => (None, None),
    };
    let footer = TerminalFooter::new(frame, width, on_prompt, footer_notice);
    let same_footer = previous.as_ref().is_some_and(|old| old.footer == footer);
    let mut error_pages = None;
    let mut error_start = body_height;
    let mut body_rows = if let Some(errors) = errors {
        let limit = usize::from(body_height.min(MAX_ERROR_ROWS));
        let accompanying = accompanying.filter(|_| limit > 1);
        let limit = limit - usize::from(accompanying.is_some());
        let mut rows = wrapped_error_rows(errors, usize::from(width), Some(limit));
        if rows.len() > limit {
            let page_size = limit - 1;
            let start = previous
                .as_ref()
                .and_then(|frame| frame.error_pages.as_ref())
                .filter(|previous| previous.rows == rows && previous.page_size == page_size)
                .map_or(0, |previous| previous.start);
            let pages = ErrorPages {
                rows,
                page_size,
                start,
            };
            rows = pages.visible(usize::from(width));
            error_pages = Some(pages);
        }
        if let Some(message) = accompanying {
            rows.insert(
                0,
                clip_to_width(&sanitize(message), usize::from(width))
                    .0
                    .to_owned(),
            );
        }
        error_start -= u16::try_from(rows.len()).expect("the error rows fit the terminal height");
        let mut visible = frame.rows[..frame.rows.len().min(usize::from(error_start))].to_vec();
        visible.resize_with(usize::from(error_start), FrameRow::default);
        visible.extend(rows.into_iter().map(|mut text| {
            text.extend(std::iter::repeat_n(' ', usize::from(width) - text.width()));
            FrameRow {
                spans: vec![Span {
                    base_style: None,
                    text,
                    style: "status".into(),
                }],
            }
        }));
        visible
    } else {
        frame.rows.clone()
    };

    let cursor = frame.cursor.and_then(|(x, y)| {
        if footer_notice.is_some() || width == 0 || height == 0 {
            return None;
        }
        let x = x.min(width - 1);
        let y = if on_prompt {
            height - 1
        } else {
            let row = y.min(height.saturating_sub(2));
            if errors.is_some() && row >= error_start {
                return None;
            }
            row
        };
        let style = match frame.cursor_shape {
            CursorShape::Block if !on_prompt && body_height > 0 => {
                let row = usize::from(y);
                if row >= body_rows.len() {
                    body_rows.resize_with(row + 1, FrameRow::default);
                }
                paint_block_cursor(&mut body_rows[row], usize::from(x), usize::from(width));
                None
            }
            CursorShape::Block => Some(SetCursorStyle::SteadyBlock),
            CursorShape::Bar => Some(SetCursorStyle::SteadyBar),
            CursorShape::Underline => Some(SetCursorStyle::SteadyUnderScore),
        };
        Some((x, y, style))
    });

    body.publish(stdout, |body, mut writer| {
        let writer = &mut writer;
        queue!(writer, Hide)?;
        body.write(writer, body_rows, &frame.styles, (width, body_height))?;

        if height > 0 && !same_footer {
            footer.write(writer, width, height - 1)?;
        }

        if let Some((x, y, style)) = cursor {
            if let Some(style) = style {
                queue!(writer, style, MoveTo(x, y), Show)?;
            } else {
                queue!(writer, MoveTo(x, y))?;
            }
        }

        queue!(writer, ResetColor)?;
        Ok(())
    })
    .context("flush terminal frame")?;

    *presented = Some(PresentedFrame {
        error_rows: error_start..body_height,
        error_pages,
        size: (width, height),
        body,
        footer,
    });
    Ok(())
}
