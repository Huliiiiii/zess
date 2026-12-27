use std::{ops::Range, path::Path};

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use zess_git::{DiffSide, DiffSource, patch::LineKind};
use zess_plugin::PreviewArea;
use zess_plugin::review::{IndexRepresentation, ReviewQuote, ReviewSource};
use zess_text::{
    PreviewViewport, RenderResult, TextBuffer,
    diff::{Diff, Selection},
};
use zess_ui::{FrameRow, SELECTION_MATCH_STYLE, scroll_with_margin, spans_width};

use super::{PREVIEW_VIEW, span};
use crate::{
    pages::live_diff::{Layout, PatchProjection, SectionSource, header},
    presentation::{ChangedLine, DiffRowLayout, HunkMarker, diff_filler, diff_filler_char},
};

struct Source {
    buffer: TextBuffer,
    raw: Vec<usize>,
    split: Vec<usize>,
    unified: Vec<usize>,
}

impl Source {
    fn new(diff: &Diff, side: SectionSource) -> Self {
        let mut content = String::new();
        let mut raw = Vec::new();
        for (row, metadata) in diff.index.rows.iter().enumerate() {
            if match side {
                SectionSource::Baseline => metadata.old_line.is_none(),
                SectionSource::Current => metadata.new_line.is_none(),
            } {
                continue;
            }
            let Some(line) = diff.source_text(row) else {
                continue;
            };
            if !raw.is_empty() && !content.ends_with('\n') {
                content.push('\n');
            }
            raw.push(row);
            content.push_str(line);
        }
        // A trailing line ending separates real source lines, but does not add a patch row.
        let content = content
            .strip_suffix("\r\n")
            .or_else(|| content.strip_suffix('\n'))
            .unwrap_or(&content);
        let path = match diff.files.as_slice() {
            [file] if side == SectionSource::Baseline => file
                .target
                .original_path
                .as_ref()
                .unwrap_or(&file.target.path)
                .as_str(),
            [file] => &file.target.path,
            _ => "",
        };
        Self {
            buffer: TextBuffer::new_remote_preview(content, Path::new(path)),
            raw,
            split: Vec::new(),
            unified: Vec::new(),
        }
    }

    fn display(&self, layout: Layout) -> &[usize] {
        match layout {
            Layout::Split => &self.split,
            Layout::Unified => &self.unified,
        }
    }

    fn visible(&self, layout: Layout, rows: &Range<usize>) -> Range<usize> {
        let display = self.display(layout);
        display.partition_point(|&row| row < rows.start)
            ..display.partition_point(|&row| row < rows.end)
    }
}

#[derive(Default)]
struct PatchLayout {
    len: usize,
    headers: Vec<usize>,
}

impl PatchLayout {
    fn add_headers(&mut self, files: usize) {
        while self.headers.len() < files {
            self.headers.push(self.len);
            self.len += 1;
        }
    }

    fn push(&mut self, diff: &Diff, raw: usize) -> usize {
        if diff.files.len() > 1
            && let Some(file) = diff.file_index(raw)
        {
            self.add_headers(file + 1);
        }
        let row = self.len;
        self.len += 1;
        row
    }

    fn finish(&mut self, diff: &Diff) {
        if diff.files.len() > 1 {
            self.add_headers(diff.files.len());
        }
    }

    fn paint(&self, diff: &Diff, width: usize, render: &mut RenderResult) {
        let start = self.headers.partition_point(|&row| row < render.scroll);
        for (&row, file) in self.headers[start..].iter().zip(&diff.files[start..]) {
            let Some(line) = render.rows.get_mut(row - render.scroll) else {
                break;
            };
            *line = header(&file.target.path, width);
        }
    }
}

pub(super) struct Highlight<'a> {
    pub(super) selection: &'a Selection,
    pub(super) search_match: bool,
}

pub(super) struct DiffText {
    before: Source,
    after: Source,
    projection: PatchProjection,
    split: PatchLayout,
    unified: PatchLayout,
    pub(super) layout: Layout,
    pub(super) side: SectionSource,
    patch_selection: Option<(Vec<zess_text::Cursor>, zess_text::TextMode)>,
    last_cursor: Option<usize>,
}

impl DiffText {
    pub(super) fn new(diff: &Diff, raw: Option<usize>) -> Option<Box<Self>> {
        let mut before = Source::new(diff, SectionSource::Baseline);
        let mut after = Source::new(diff, SectionSource::Current);
        if before.raw.is_empty() && after.raw.is_empty() {
            return None;
        }
        let projection = PatchProjection::new(
            (&before.buffer, &before.raw),
            (&after.buffer, &after.raw),
            &diff.index.blocks,
        );
        let mut split = PatchLayout::default();
        for (left, right) in projection.rows() {
            let raw = match (left, right) {
                (Some(line), _) => before.raw[line],
                (_, Some(line)) => after.raw[line],
                _ => unreachable!("each projected row belongs to at least one side"),
            };
            let row = split.push(diff, raw);
            if left.is_some() {
                before.split.push(row);
            }
            if right.is_some() {
                after.split.push(row);
            }
        }
        split.finish(diff);
        let mut unified = PatchLayout::default();
        for raw in 0..diff.index.rows.len() {
            let left = before.raw.get(before.unified.len()) == Some(&raw);
            let right = after.raw.get(after.unified.len()) == Some(&raw);
            if !left && !right {
                continue;
            }
            let row = unified.push(diff, raw);
            if left {
                before.unified.push(row);
            }
            if right {
                after.unified.push(row);
            }
        }
        unified.finish(diff);
        let mut text = Box::new(Self {
            before,
            after,
            projection,
            split,
            unified,
            layout: Layout::Split,
            side: SectionSource::Current,
            patch_selection: None,
            last_cursor: None,
        });
        text.goto_raw(raw);
        Some(text)
    }

    const fn source(&self) -> &Source {
        match self.side {
            SectionSource::Baseline => &self.before,
            SectionSource::Current => &self.after,
        }
    }

    const fn opposite(&self) -> (&Source, SectionSource) {
        match self.side {
            SectionSource::Baseline => (&self.after, SectionSource::Current),
            SectionSource::Current => (&self.before, SectionSource::Baseline),
        }
    }

    pub(super) const fn buffer(&self) -> &TextBuffer {
        &self.source().buffer
    }

    pub(super) fn restore_selection(&mut self, previous: &Self, old: &Diff, new: &Diff) -> bool {
        if old.source != new.source {
            return false;
        }
        let mut cursors = previous.buffer().selections(PREVIEW_VIEW);
        for cursor in &mut cursors {
            let Some(rows) = previous.selected_rows(cursor) else {
                return false;
            };
            let Some(raw) = new.matching_row(old, rows[0]) else {
                return false;
            };
            let source = &self.source().raw;
            let Ok(start) = source.binary_search(&raw) else {
                return false;
            };
            let Some(restored) = source.get(start..start + rows.len()) else {
                return false;
            };
            if !restored
                .iter()
                .zip(rows)
                .all(|(&row, &original)| new.same_source_row(row, old, original))
            {
                return false;
            }
            let origin = cursor.row.min(cursor.anchor_row);
            cursor.row = start + (cursor.row - origin);
            cursor.anchor_row = start + (cursor.anchor_row - origin);
        }
        let view = previous.buffer().view(PREVIEW_VIEW);
        let buffer = self.buffer_mut();
        buffer.set_selections(PREVIEW_VIEW, &cursors, view.selection().primary_index());
        buffer
            .set_text_mode(PREVIEW_VIEW, view.text_mode())
            .expect("the previous preview used a read-only text mode");
        if previous.patch_selected() {
            self.mark_patch_selection();
        } else {
            self.patch_selection = None;
        }
        true
    }

    pub(super) const fn buffer_mut(&mut self) -> &mut TextBuffer {
        match self.side {
            SectionSource::Baseline => &mut self.before.buffer,
            SectionSource::Current => &mut self.after.buffer,
        }
    }

    pub(super) fn poll_syntax(&mut self) -> bool {
        self.before.buffer.poll_syntax() | self.after.buffer.poll_syntax()
    }

    pub(super) fn split(&self, diff: &Diff) -> anyhow::Result<Box<Self>> {
        let mut copy = Self::new(diff, self.cursor_raw_row())
            .expect("a preview with source text still has selectable patch rows");
        copy.side = self.side;
        copy.layout = self.layout;
        let state = self.buffer().view(PREVIEW_VIEW).workspace_state();
        copy.buffer_mut().restore_view(
            PREVIEW_VIEW,
            &state.ranges,
            state.primary,
            &state.mode,
            state.scroll,
            state.horizontal_scroll,
        )?;
        copy.patch_selection.clone_from(&self.patch_selection);
        copy.last_cursor = self.last_cursor;
        Ok(copy)
    }

    pub(super) fn focus_side(&mut self, diff: &Diff, side: SectionSource) -> bool {
        if self.side == side {
            return false;
        }
        let line = self.buffer().view(PREVIEW_VIEW).cursor().0;
        let Some(&display) = self.source().display(self.layout).get(line) else {
            return false;
        };
        let target = match side {
            SectionSource::Baseline => &self.before,
            SectionSource::Current => &self.after,
        };
        let file = diff.file_index(self.source().raw[line]);
        let first = target
            .raw
            .partition_point(|&row| diff.file_index(row) < file);
        let end = target
            .raw
            .partition_point(|&row| diff.file_index(row) <= file);
        if first == end {
            return false;
        }
        let line = first
            + target.display(self.layout)[first..end]
                .partition_point(|&row| row < display)
                .min(end - first - 1);
        self.side = side;
        self.buffer_mut().goto_line(PREVIEW_VIEW, line);
        self.patch_selection = None;
        true
    }

    pub(super) fn goto_raw(&mut self, raw: Option<usize>) {
        if let Some(row) = raw {
            if self.before.raw.binary_search(&row).is_err() {
                self.side = SectionSource::Current;
            } else if self.after.raw.binary_search(&row).is_err() {
                self.side = SectionSource::Baseline;
            }
        } else if self.source().raw.is_empty() {
            self.side = self.opposite().1;
        }
        let line = raw
            .and_then(|r| self.source().raw.binary_search(&r).ok())
            .unwrap_or(0);
        self.buffer_mut().goto_line(PREVIEW_VIEW, line);
        self.mark_patch_selection();
        self.last_cursor = None;
    }

    pub(super) fn mark_patch_selection(&mut self) {
        let cursors = self.buffer().selections(PREVIEW_VIEW);
        if cursors.iter().any(|cursor| {
            self.selected_rows(cursor)
                .is_some_and(|rows| rows.windows(2).any(|pair| pair[1] != pair[0] + 1))
        }) {
            // A drag on one side must not select changes from the opposite column.
            self.patch_selection = None;
            return;
        }
        self.patch_selection = Some((cursors, self.buffer().view(PREVIEW_VIEW).text_mode()));
    }

    pub(super) fn patch_selected(&self) -> bool {
        self.patch_selection
            .as_ref()
            .is_some_and(|(cursors, mode)| {
                self.buffer().view(PREVIEW_VIEW).text_mode() == *mode
                    && self.buffer().selections(PREVIEW_VIEW) == *cursors
            })
    }

    pub(super) fn retain_patch_selection(&mut self) {
        if !self.patch_selected() {
            self.patch_selection = None;
        }
    }

    fn selected_rows(&self, cursor: &zess_text::Cursor) -> Option<&[usize]> {
        let start = cursor.row.min(cursor.anchor_row);
        let end = cursor.row.max(cursor.anchor_row);
        self.source().raw.get(start..=end)
    }

    pub(super) fn review_quote(&self, diff: &Diff, selection: &Selection) -> Result<ReviewQuote> {
        if self.patch_selected() {
            let row = selection.row().context("Select a source line to comment")?;
            // The default block highlight follows the cursor without extending its selection.
            if matches!(selection, Selection::Range { .. }) {
                let range = selection
                    .rows(&diff.index)
                    .context("Select a source range")?;
                return self.quote_rows(
                    diff,
                    range.filter(|&row| selection.contains(&diff.index, row)),
                );
            }
            return self.quote_rows(diff, std::iter::once(row));
        }
        let lines = self.buffer().selected_line_range(PREVIEW_VIEW)?;
        let rows = self
            .source()
            .raw
            .get(lines)
            .context("Select source lines to comment")?;
        self.quote_rows(diff, rows.iter().copied())
    }

    fn quote_rows(
        &self,
        diff: &Diff,
        mut rows: impl Iterator<Item = usize>,
    ) -> Result<ReviewQuote> {
        let first = rows.next().context("Select a source line to comment")?;
        let source = match diff.source.as_ref().context("No Git source revision")? {
            DiffSource::Commit { .. } => {
                let line = diff
                    .commit_line(first, Some(self.side))
                    .context("No source for this revision")?;
                ReviewSource::Commit {
                    path: line.path.into(),
                    commit: line.commit.into(),
                }
            }
            DiffSource::Changes { side } => {
                let path = diff
                    .source_path(first, Some(self.side))
                    .context("No Git source path")?
                    .into();
                match (side, self.side) {
                    (DiffSide::Staged, SectionSource::Baseline) => ReviewSource::Head { path },
                    (DiffSide::Staged, SectionSource::Current)
                    | (DiffSide::Unstaged, SectionSource::Baseline) => ReviewSource::Index {
                        path,
                        representation: IndexRepresentation::Blob,
                    },
                    (DiffSide::Unstaged, SectionSource::Current) => ReviewSource::Worktree { path },
                }
            }
        };
        let line = |row: usize| match self.side {
            SectionSource::Baseline => diff.index.rows[row].old_line,
            SectionSource::Current => diff.index.rows[row].new_line,
        };
        let start_line = line(first).context("No source on this side of the diff")?;
        let mut quote = ReviewQuote {
            source,
            start_line,
            end_line: start_line,
            code: String::new(),
        };
        for (offset, row) in std::iter::once(first).chain(rows).enumerate() {
            ensure!(offset < ReviewQuote::MAX_LINES, "Too many lines to quote");
            ensure!(
                diff.file_index(row) == diff.file_index(first)
                    && line(row) == Some(start_line + offset),
                "Select consecutive lines from one file and one side of the diff"
            );
            let text = diff
                .source_text(row)
                .context("No source text on this row")?;
            ensure!(
                quote.code.len() + text.len() <= ReviewQuote::MAX_BYTES,
                "Selection is too large to quote"
            );
            quote.end_line = start_line + offset;
            quote.code.push_str(text);
        }
        quote.validate()?;
        Ok(quote)
    }

    pub(super) fn cursor_raw_row(&self) -> Option<usize> {
        let line = self.buffer().view(PREVIEW_VIEW).cursor().0;
        self.source().raw.get(line).copied()
    }

    pub(super) fn visible_target(&self, diff: &Diff, visible: Range<usize>) -> Option<usize> {
        let source = self.source();
        let lines = source.visible(self.layout, &visible);
        if lines.contains(&source.buffer.view(PREVIEW_VIEW).cursor().0) {
            return None;
        }
        let target = |source: &Source| {
            let lines = source.visible(self.layout, &visible);
            let rows = &source.raw[lines];
            rows.iter()
                .copied()
                .find(|&row| diff.index.rows[row].block.is_some())
                .or_else(|| rows.get(rows.len() / 2).copied())
        };
        target(source).or_else(|| target(self.opposite().0))
    }

    pub(super) fn hit(&self, area: PreviewArea, x: usize, row: usize) -> Option<PatchHit> {
        let hit = |source: &Source, side| {
            let line = source.display(self.layout).binary_search(&row).ok()?;
            Some(PatchHit {
                raw: source.raw[line],
                side: Some(side),
            })
        };
        if self.layout == Layout::Unified {
            let (other, side) = self.opposite();
            return hit(self.source(), self.side).or_else(|| hit(other, side));
        }
        let (left, right) = area.split_preview();
        if x < left.x + left.width {
            hit(&self.before, SectionSource::Baseline)
        } else if x >= right.x {
            hit(&self.after, SectionSource::Current)
        } else {
            None
        }
    }

    pub(super) fn focus_hit(&mut self, hit: PatchHit, extend: bool) -> bool {
        let Some(side) = hit.side else { return false };
        if extend && self.side != side {
            return false;
        }
        self.side = side;
        true
    }

    pub(super) fn render(
        &mut self,
        diff: &Diff,
        viewport: &mut PreviewViewport,
        focus: bool,
        highlight: Highlight<'_>,
        follow: bool,
        options: Option<&Value>,
    ) -> RenderResult {
        let source = self.source();
        let cursor = source
            .display(self.layout)
            .get(source.buffer.view(PREVIEW_VIEW).cursor().0)
            .copied();
        let layout = match self.layout {
            Layout::Split => &self.split,
            Layout::Unified => &self.unified,
        };
        let len = layout.len;
        if (follow || focus && self.last_cursor.is_some() && self.last_cursor != cursor)
            && let Some(row) = cursor
        {
            viewport.scroll = scroll_with_margin(viewport.scroll, row, viewport.height, 5);
        }
        self.last_cursor = cursor;
        viewport.scroll = viewport
            .scroll
            .min(len.saturating_sub(viewport.height.max(1)));
        let mut render = RenderResult {
            scroll: viewport.scroll,
            cursor: None,
            source_lines: Vec::new(),
            rows: vec![FrameRow::default(); viewport.height.min(len)],
            hit_positions: vec![Vec::new(); viewport.height.min(len)],
        };
        let paint = PatchPaint {
            diff,
            projection: &self.projection,
            layout: self.layout,
            side: self.side,
            highlight: (focus && self.patch_selected()).then_some(highlight),
            options,
        };
        let area = PreviewArea {
            x: 0,
            y: 0,
            width: viewport.width,
            height: viewport.height,
        };
        let (left, right) = match self.layout {
            Layout::Split => area.split_preview(),
            Layout::Unified => (area, area),
        };
        paint.column(
            &mut self.before,
            SectionSource::Baseline,
            left,
            focus,
            &mut render,
        );
        if self.layout == Layout::Split {
            for row in &mut render.rows {
                row.spans.push(span("│", "ui.window"));
            }
        }
        paint.column(
            &mut self.after,
            SectionSource::Current,
            right,
            focus,
            &mut render,
        );
        layout.paint(diff, area.width, &mut render);
        viewport.horizontal_scroll = self.buffer().view(PREVIEW_VIEW).horizontal_scroll();
        render
    }
}

struct PatchPaint<'a> {
    diff: &'a Diff,
    projection: &'a PatchProjection,
    layout: Layout,
    side: SectionSource,
    highlight: Option<Highlight<'a>>,
    options: Option<&'a Value>,
}

impl PatchPaint<'_> {
    fn column(
        &self,
        source: &mut Source,
        side: SectionSource,
        area: PreviewArea,
        focused: bool,
        render: &mut RenderResult,
    ) {
        let focused = focused && self.side == side;
        let layout =
            DiffRowLayout::new(area.width, self.options, Some(self.diff.line_number_width))
                .with_change_gutter();
        let visible = source.visible(
            self.layout,
            &(render.scroll..render.scroll + render.rows.len()),
        );
        let lines = source.buffer.render_projected(
            PREVIEW_VIEW,
            layout.body_width(),
            vec![visible.clone()],
            focused,
            None,
        );
        if let Some((x, y)) = lines.cursor.filter(|_| focused)
            && let Some(&row) = source
                .display(self.layout)
                .get(visible.start + usize::from(y))
        {
            render.cursor = u16::try_from(area.x + layout.body_start() + usize::from(x))
                .ok()
                .zip(u16::try_from(row - render.scroll).ok());
        }
        let marker = matches!(
            self.diff.source,
            Some(DiffSource::Changes {
                side: DiffSide::Staged
            })
        )
        .then_some(HunkMarker::Staged);
        for ((line, mut body), hits) in visible.zip(lines.rows).zip(lines.hit_positions) {
            let raw = source.raw[line];
            let row = source.display(self.layout)[line] - render.scroll;
            let metadata = &self.diff.index.rows[raw];
            if self.layout == Layout::Unified
                && self.side != side
                && metadata.kind == Some(LineKind::Context)
            {
                continue;
            }
            let change = match metadata.kind {
                Some(LineKind::Deletion) => Some(ChangedLine::Deleted),
                Some(LineKind::Addition) => Some(ChangedLine::Added),
                _ => None,
            };
            let style = change.map(|c| c.with_marker(marker));
            if let (Some(change), Some(style)) = (change, style) {
                let ranges = self.projection.inline(raw, change);
                style.paint_ranges(&mut body.spans, layout.body_width(), &hits, &ranges);
            }
            let width = spans_width(&body.spans);
            if width < layout.body_width() {
                body.spans
                    .push(span(" ".repeat(layout.body_width() - width), ""));
            }
            let number = match side {
                SectionSource::Baseline => metadata.old_line,
                SectionSource::Current => metadata.new_line,
            };
            let selected = self
                .highlight
                .as_ref()
                .is_some_and(|h| h.selection.contains(&self.diff.index, raw));
            if self
                .highlight
                .as_ref()
                .is_some_and(|h| h.search_match && h.selection.row() == Some(raw))
            {
                for span in &mut body.spans {
                    span.base_style = Some(std::mem::take(&mut span.style));
                    span.style = SELECTION_MATCH_STYLE.into();
                }
            }
            let cell = layout.decorate(body.spans, number, style, selected);
            render.rows[row].spans.extend(cell.spans);
            let positions = &mut render.hit_positions[row];
            positions.resize(
                area.x + layout.body_start(),
                source.buffer.line_to_char(line),
            );
            positions.extend(hits);
            let end = positions
                .last()
                .copied()
                .unwrap_or_else(|| source.buffer.line_to_char(line));
            positions.resize(area.x + area.width, end);
        }
        if self.layout == Layout::Unified {
            return;
        }
        let filler = diff_filler_char(self.options);
        for row in &mut render.rows {
            let end = area.x + area.width;
            let width = spans_width(&row.spans);
            if end > width {
                row.spans.push(diff_filler(filler, end - width));
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct PatchHit {
    pub(super) raw: usize,
    pub(super) side: Option<SectionSource>,
}
