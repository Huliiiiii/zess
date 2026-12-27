#[cfg(test)]
mod tests;

use std::{collections::BTreeSet, ops::Range};

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use zess_protocol::{CodeActionChange, CodeActionChangeId, CodeActionPreview, CodeActionSelection};
use zess_ui::{Frame, FrameRow, SELECTION_STYLE, Span, fit_matches};

use crate::{
    presentation::{ChangedLine, DiffRowLayout, diff_line_number},
    terminal_frame::sanitize,
};

pub(super) struct ActionPreview {
    title: String,
    server: String,
    command: Option<String>,
    files: Vec<File>,
    changes: Vec<Change>,
    selected: BTreeSet<CodeActionChangeId>,
    focused: usize,
    pages: Vec<Position>,
}

impl ActionPreview {
    pub(super) fn new(title: String, server: String, preview: CodeActionPreview) -> Self {
        let mut files = Vec::with_capacity(preview.files.len());
        let mut changes = Vec::new();
        for file in preview.files {
            let start = changes.len();
            changes.extend(
                file.changes
                    .iter()
                    .map(|change| Change::new(files.len(), change)),
            );
            files.push(File {
                path: sanitize(&file.path).into_owned(),
                modified: file.modified_before_edit,
                changes: start..changes.len(),
            });
        }

        let [title, server] = [title, server].map(|text| sanitize(&text).into_owned());
        Self {
            title,
            server,
            command: preview.command.map(|name| sanitize(&name).into_owned()),
            files,
            selected: changes.iter().map(|change| change.id).collect(),
            changes,
            focused: 0,
            pages: Vec::new(),
        }
    }

    pub(super) const fn can_select(&self) -> bool {
        self.command.is_none()
    }

    pub(super) fn selection(&self) -> Option<CodeActionSelection> {
        if self.selected.is_empty() {
            None
        } else if self.selected.len() == self.changes.len() {
            Some(CodeActionSelection::All)
        } else {
            Some(CodeActionSelection::Selected(
                self.selected.iter().copied().collect(),
            ))
        }
    }

    pub(super) fn toggle_change(&mut self) {
        self.toggle(self.focused..self.focused + 1);
    }

    pub(super) fn toggle_file(&mut self) {
        let file = &self.files[self.changes[self.focused].file];
        self.toggle(file.changes.clone());
    }

    pub(super) fn toggle_all(&mut self) {
        self.toggle(0..self.changes.len());
    }

    fn toggle(&mut self, range: Range<usize>) {
        if !self.can_select() {
            return;
        }
        let changes = &self.changes[range];
        if changes
            .iter()
            .all(|change| self.selected.contains(&change.id))
        {
            for change in changes {
                self.selected.remove(&change.id);
            }
        } else {
            self.selected.extend(changes.iter().map(|change| change.id));
        }
    }

    pub(super) fn navigate(&mut self, forward: bool) {
        let next = if forward {
            (self.focused + 1).min(self.changes.len() - 1)
        } else {
            self.focused.saturating_sub(1)
        };
        if next != self.focused {
            self.focused = next;
            self.pages.clear();
        }
    }

    pub(super) fn scroll_page(&mut self, forward: bool, width: u16, height: u16) {
        if !forward {
            self.pages.pop();
            return;
        }
        let body = usize::from(height.saturating_sub(2))
            .saturating_sub(self.header(width.into(), height).len());
        if body == 0 || width == 0 {
            return;
        }
        let change = &self.changes[self.focused];
        let layout = change.layout(width.into());
        let mut start = self.pages.last().copied().unwrap_or_default();
        for _ in 0..body {
            if change.next_fragment(&layout, &mut start).is_none() {
                return;
            }
        }
        if start.line < change.lines.len() {
            self.pages.push(start);
        }
    }

    fn header(&self, width: usize, height: u16) -> Vec<FrameRow> {
        let room = usize::from(height.saturating_sub(3));
        let mut rows = Vec::new();
        let selected = format!("{}/{} selected", self.selected.len(), self.changes.len());
        let files = self.files.len();
        let noun = if files == 1 { "file" } else { "files" };
        let partial = !self.selected.is_empty() && self.selected.len() < self.changes.len();
        let title_room = if self.command.is_some() {
            room.saturating_sub(2)
        } else {
            room.saturating_sub(usize::from(partial))
        };
        if title_room > 0 {
            let mut heading = format!("{selected} · {files} {noun}  {}", self.server);
            let separate = heading.width() + " · ".width() + self.title.width() > width;
            if !separate {
                heading.push_str(" · ");
                heading.push_str(&self.title);
            }
            if "Preview · ".width() + heading.width() <= width {
                heading.insert_str(0, "Preview · ");
            }
            rows.push(FrameRow {
                spans: fit_matches(&heading, "ui.heading", width, &[]),
            });
            if separate && title_room >= 2 {
                let spans = if self.title.width() > width && width > 0 {
                    let (prefix, _) = fragment(&self.title, width - 1);
                    fit_matches(&format!("{prefix}…"), "ui.heading", width, &[])
                } else {
                    fit_matches(&self.title, "ui.heading", width, &[])
                };
                rows.push(FrameRow { spans });
            }
        }

        let mut push = |text: &str, style: &str, limit: usize| {
            let mut rest = text;
            while rows.len() < limit && !rest.is_empty() {
                let (part, consumed) = fragment(rest, width);
                rows.push(FrameRow {
                    spans: fit_matches(part, style, width, &[]),
                });
                rest = &rest[consumed..];
            }
        };
        if let Some(command) = &self.command {
            push(
                "Command may make more edits. Apply all only.",
                "status",
                room.saturating_sub(1),
            );
            push(command, "ui.heading", room);
        } else if partial {
            let warning = "Partial edits may leave references unresolved.";
            if warning.width() <= width {
                push(warning, "status", room);
            } else {
                push("References may break.", "status", room.min(4));
            }
        }
        rows
    }

    pub(super) fn render(&self, frame: &mut Frame, hints: &str) {
        let width = usize::from(frame.width);
        frame.cursor = None;
        frame.prompt.clear();
        hints.clone_into(&mut frame.status);
        frame.rows = self.header(width, frame.height);
        let height = usize::from(frame.height.saturating_sub(1));

        for (index, change) in self.changes.iter().enumerate().skip(self.focused) {
            if frame.rows.len() >= height {
                break;
            }
            let focused = index == self.focused;
            if height > 1 {
                frame.rows.push(self.heading(index, width));
            }
            let layout = change.layout(width);
            let mut start = if focused {
                self.pages.last().copied().unwrap_or_default()
            } else {
                Position::default()
            };
            while frame.rows.len() < height {
                let Some(row) = change.next_row(&layout, &mut start) else {
                    break;
                };
                frame.rows.push(row);
            }
        }
        frame.rows.resize_with(height, FrameRow::default);
    }

    fn heading(&self, index: usize, width: usize) -> FrameRow {
        let change = &self.changes[index];
        let file = &self.files[change.file];
        let (cursor, style) = if self.focused == index {
            ('>', SELECTION_STYLE)
        } else {
            (' ', "ui.heading")
        };
        let check = if self.selected.contains(&change.id) {
            "[x]"
        } else {
            "[ ]"
        };
        let modified = if file.modified { " [unsaved]" } else { "" };
        let mut heading = format!(
            "{cursor} {check} {}/{}{modified}  ",
            index + 1,
            self.changes.len()
        );
        let mut path = file.path.as_str();
        if heading.width() + path.width() > width {
            heading.push('…');
            let mut room = width.saturating_sub(heading.width());
            path = "";
            for (offset, glyph) in file.path.grapheme_indices(true).rev() {
                let Some(left) = room.checked_sub(glyph.width()) else {
                    break;
                };
                room = left;
                path = &file.path[offset..];
            }
        }
        heading.push_str(path);
        FrameRow {
            spans: fit_matches(&heading, style, width, &[]),
        }
    }
}

struct File {
    path: String,
    modified: bool,
    changes: Range<usize>,
}

struct Change {
    id: CodeActionChangeId,
    file: usize,
    lines: Vec<Line>,
    digits: usize,
}

impl Change {
    fn new(file: usize, change: &CodeActionChange) -> Self {
        let mut lines = Vec::new();
        let before = change.modified_line - change.context_before.lines().count();
        Line::append(&mut lines, &change.context_before, before, None);
        Line::append(
            &mut lines,
            &change.removed,
            change.original_line,
            Some(ChangedLine::Deleted),
        );
        Line::append(
            &mut lines,
            &change.added,
            change.modified_line,
            Some(ChangedLine::Added),
        );
        let after = change.modified_line + change.added.lines().count();
        Line::append(&mut lines, &change.context_after, after, None);
        let digits = lines
            .iter()
            .map(|line| line.number)
            .max()
            .unwrap_or(1)
            .to_string()
            .len();
        Self {
            id: change.id,
            file,
            lines,
            digits,
        }
    }

    fn layout(&self, width: usize) -> DiffRowLayout {
        let numbers = (width >= self.digits + 8).then_some(self.digits);
        DiffRowLayout::new(width, None, numbers)
    }

    fn next_fragment<'a>(
        &'a self,
        layout: &DiffRowLayout,
        start: &mut Position,
    ) -> Option<&'a str> {
        let line = self.lines.get(start.line)?;
        let width = layout.body_width();
        let room = width - marker(line.kind, width).len();
        let (part, consumed) = fragment(&line.text[start.byte..], room);
        start.byte += consumed;
        if start.byte == line.text.len() {
            start.line += 1;
            start.byte = 0;
        }
        Some(part)
    }

    fn next_row(&self, layout: &DiffRowLayout, start: &mut Position) -> Option<FrameRow> {
        let line = self.lines.get(start.line)?;
        let number = (start.byte == 0).then_some(line.number);
        let text = self.next_fragment(layout, start)?;
        let width = layout.body_width();
        let marker = marker(line.kind, width);
        let change = line.kind.map(|kind| kind.with_marker(None));
        let mut spans = vec![
            diff_line_number(marker.into(), change),
            Span {
                text: text.into(),
                style: String::new(),
                base_style: None,
            },
        ];
        if let Some(change) = change {
            change.paint(&mut spans, width);
        }
        Some(layout.decorate(spans, number, change, false))
    }
}

const fn marker(kind: Option<ChangedLine>, width: usize) -> &'static str {
    if width < 4 {
        return "";
    }
    match kind {
        Some(ChangedLine::Added) => "+ ",
        Some(ChangedLine::Deleted) => "- ",
        None => "  ",
    }
}

fn fragment(text: &str, width: usize) -> (&str, usize) {
    let mut used = 0;
    for (offset, glyph) in text.grapheme_indices(true) {
        used += glyph.width();
        if used > width {
            return if offset == 0 {
                ("…", glyph.len())
            } else {
                (&text[..offset], offset)
            };
        }
    }
    (text, text.len())
}

#[derive(Clone, Copy, Default)]
struct Position {
    line: usize,
    byte: usize,
}

struct Line {
    number: usize,
    kind: Option<ChangedLine>,
    text: String,
}

impl Line {
    fn append(lines: &mut Vec<Self>, text: &str, first: usize, kind: Option<ChangedLine>) {
        lines.extend(text.split_inclusive('\n').enumerate().map(|(offset, raw)| {
            let (body, ending) = if let Some(body) = raw.strip_suffix("\r\n") {
                (body, " ␍")
            } else if let Some(body) = raw.strip_suffix('\n') {
                (body, "")
            } else {
                (raw, " [no newline]")
            };
            let mut text = sanitize(body).into_owned();
            text.push_str(ending);
            Self {
                number: first + offset + 1,
                kind,
                text,
            }
        }));
    }
}
