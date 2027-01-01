pub(crate) mod navigation;

use std::ops::Range;

use unicode_width::UnicodeWidthStr;
use zess_plugin::{PreviewArea, StatusConfig, status_format_template};
use zess_protocol::{SessionSnapshot, workspace_view::DocumentPane};
use zess_text::{RenderResult, TextBuffer};
use zess_ui::{FrameRow, Span, fit};

use crate::{documents::Documents, presentation::LineNumbers, workbench::text_view_options};

#[derive(Default)]
pub(crate) struct LinePositions {
    runs: Vec<(Range<usize>, usize)>,
}

impl LinePositions {
    pub(crate) fn push(&mut self, lines: Range<usize>, first: usize) {
        self.runs.push((lines, first));
    }

    pub(crate) fn anchored_at(&self, line: usize) -> LineNumbers {
        self.position(line).map_or_default(LineNumbers::Relative)
    }

    pub(crate) fn position(&self, line: usize) -> Option<usize> {
        let index = self.runs.partition_point(|(lines, _)| lines.end <= line);
        let (lines, first) = self.runs.get(index)?;
        lines.contains(&line).then(|| first + (line - lines.start))
    }
}

/// Row zero is the file header. Body rows include folds and wrapped continuations.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct SectionPosition {
    pub(crate) file: usize,
    pub(crate) row: usize,
}

pub(crate) struct VisibleSection {
    pub(crate) file: usize,
    pub(crate) header: Option<PreviewArea>,
    pub(crate) body: PreviewArea,
    pub(crate) first_display_row: usize,
}

pub(crate) struct SectionLayout<F> {
    count: usize,
    body_rows: F,
}

impl<F: Fn(usize) -> usize> SectionLayout<F> {
    pub(crate) const fn new(count: usize, body_rows: F) -> Self {
        Self { count, body_rows }
    }

    pub(crate) fn rows(&self, file: usize) -> usize {
        1 + (self.body_rows)(file)
    }

    pub(crate) fn shifted(&self, mut position: SectionPosition, delta: isize) -> SectionPosition {
        let mut remaining = delta.unsigned_abs();
        while remaining > 0 {
            if delta >= 0 {
                let rows = self.rows(position.file);
                let available = rows.saturating_sub(position.row);
                if remaining < available {
                    position.row += remaining;
                    break;
                }
                if position.file + 1 == self.count {
                    position.row = rows - 1;
                    break;
                }
                remaining -= available;
                position.file += 1;
                position.row = 0;
            } else {
                if remaining <= position.row {
                    position.row -= remaining;
                    break;
                }
                if position.file == 0 {
                    position.row = 0;
                    break;
                }
                remaining -= position.row + 1;
                position.file -= 1;
                position.row = self.rows(position.file) - 1;
            }
        }
        position
    }

    pub(crate) fn offset(
        &self,
        top: SectionPosition,
        cursor: SectionPosition,
        height: usize,
    ) -> Option<isize> {
        if cursor < top {
            return None;
        }
        let offset = if cursor.file == top.file {
            cursor.row - top.row
        } else {
            let mut offset = self.rows(top.file).checked_sub(top.row)? + cursor.row;
            for file in top.file + 1..cursor.file {
                if offset >= height {
                    return None;
                }
                offset += self.rows(file);
            }
            offset
        };
        (offset < height).then(|| isize::try_from(offset).expect("a terminal row fits an isize"))
    }

    pub(crate) fn at_screen_row(
        &self,
        top: SectionPosition,
        area: PreviewArea,
        row: u16,
    ) -> Option<SectionPosition> {
        let offset = usize::from(row).checked_sub(area.y)?;
        if top.file >= self.count || offset >= area.height {
            return None;
        }
        Some(self.shifted(
            top,
            isize::try_from(offset).expect("a terminal row fits an isize"),
        ))
    }

    /// Resolve geometry before painting so the renderer can mutably borrow each document.
    pub(crate) fn visible(
        &self,
        top: SectionPosition,
        mut area: PreviewArea,
    ) -> Vec<VisibleSection> {
        let mut visible = Vec::new();
        let mut row = top.row;
        for file in top.file..self.count {
            if area.height == 0 {
                break;
            }
            let header = (row == 0).then_some(PreviewArea { height: 1, ..area });
            if header.is_some() {
                area.height -= 1;
                area.y += 1;
            }
            let first_display_row = row.saturating_sub(1);
            let height = area
                .height
                .min((self.body_rows)(file).saturating_sub(first_display_row));
            visible.push(VisibleSection {
                file,
                header,
                body: PreviewArea { height, ..area },
                first_display_row,
            });
            area.y += height;
            area.height -= height;
            row = 0;
        }
        visible
    }
}

pub(crate) struct FileHeader<'a> {
    pub(crate) title: &'a str,
    pub(crate) style: &'a str,
    pub(crate) modified_before_edit: bool,
}

pub(crate) fn file_header(
    FileHeader {
        title,
        style,
        modified_before_edit,
    }: FileHeader<'_>,
    width: usize,
    pane: Option<DocumentPane>,
    documents: &Documents,
    state: &SessionSnapshot,
    config: Option<&StatusConfig>,
) -> FrameRow {
    let modified = pane.is_some_and(|pane| documents.is_modified(pane.buffer_id, state));
    let text = if modified || modified_before_edit {
        let options = pane.map(|pane| text_view_options(state, pane, config).2);
        let format = |name| status_format_template(config, options, name).unwrap_or_default();
        let marker = if modified { format("modified") } else { "" };
        let history = if modified_before_edit {
            format("modified-before-edit")
        } else {
            ""
        };
        let title_width = title.width();
        let available = width.saturating_sub(marker.width());
        let mut text = fit(title, available.min(title_width));
        text.push_str(marker);
        if title_width + history.width() <= available {
            text.push_str(history);
        }
        fit(&text, width)
    } else {
        fit(title, width)
    };
    FrameRow {
        spans: vec![Span {
            text,
            style: style.into(),
            base_style: None,
        }],
    }
}

/// Project ordered source lines onto consecutive screen rows, preserving cell hits.
pub(crate) fn render_lines(
    text: &mut TextBuffer,
    view_id: u64,
    width: usize,
    lines: impl Iterator<Item = usize>,
    focused: bool,
    selection: Option<&[Range<usize>]>,
) -> RenderResult {
    let mut runs: Vec<Range<usize>> = Vec::new();
    for line in lines {
        if let Some(last) = runs.last_mut()
            && last.end == line
        {
            last.end += 1;
        } else {
            runs.push(line..line + 1);
        }
    }
    text.render_projected(view_id, width, runs, focused, selection)
}
