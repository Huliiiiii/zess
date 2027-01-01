mod motion;

use std::{ops::Range, path::Path};

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use zess_git::{DiffSide, DiffSource, patch::LineKind};
use zess_plugin::{IndexRepresentation, SelectedLines, SourceRevision};
use zess_plugin::{MultiBuffer, PreviewArea};
use zess_text::{
    PreviewViewport, RenderResult, TextBuffer,
    diff::{Diff, Selection},
};
use zess_ui::{FrameRow, SELECTION_MATCH_STYLE, scroll_with_margin, spans_width};

use super::{PREVIEW_VIEW, span};
use crate::{
    multi_buffer::{SectionLayout, SectionPosition, render_lines},
    pages::live_diff::{Layout, PatchProjection, SectionSource, header},
    presentation::{
        ChangedLine, DiffRowLayout, HunkMarker, LineNumbers, diff_filler, diff_filler_char,
    },
};

struct Source {
    buffer: TextBuffer,
    raw: Vec<usize>,
    split: Vec<usize>,
    unified: Vec<usize>,
}

impl Source {
    fn new(diff: &Diff, rows: Range<usize>, side: SectionSource, path: &str) -> Self {
        let mut content = String::new();
        let mut raw = Vec::new();
        for row in rows {
            let metadata = &diff.index.rows[row];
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

struct Section {
    raw: Range<usize>,
    before: Source,
    after: Source,
    projection: PatchProjection,
    split_rows: usize,
    unified_rows: usize,
}

impl Section {
    fn new(diff: &Diff, file: usize, raw: Range<usize>) -> Self {
        let target = &diff.files[file].target;
        let mut before = Source::new(
            diff,
            raw.clone(),
            SectionSource::Baseline,
            target.original_path.as_deref().unwrap_or(&target.path),
        );
        let mut after = Source::new(diff, raw.clone(), SectionSource::Current, &target.path);
        let blocks = &diff.index.blocks;
        let start = blocks.partition_point(|b| *b.start() < raw.start);
        let end = blocks.partition_point(|b| *b.start() < raw.end);
        let projection = PatchProjection::new(
            (&before.buffer, &before.raw),
            (&after.buffer, &after.raw),
            &blocks[start..end],
        );
        let mut split_rows = 0;
        for (left, right) in projection.rows() {
            if left.is_some() {
                before.split.push(split_rows);
            }
            if right.is_some() {
                after.split.push(split_rows);
            }
            split_rows += 1;
        }
        let mut unified_rows = 0;
        for row in raw.clone() {
            let left = before.raw.get(before.unified.len()) == Some(&row);
            let right = after.raw.get(after.unified.len()) == Some(&row);
            if left {
                before.unified.push(unified_rows);
            }
            if right {
                after.unified.push(unified_rows);
            }
            unified_rows += usize::from(left || right);
        }
        Self {
            raw,
            before,
            after,
            projection,
            split_rows,
            unified_rows,
        }
    }

    const fn source(&self, side: SectionSource) -> &Source {
        match side {
            SectionSource::Baseline => &self.before,
            SectionSource::Current => &self.after,
        }
    }

    const fn rows(&self, layout: Layout) -> usize {
        match layout {
            Layout::Split => self.split_rows,
            Layout::Unified => self.unified_rows,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Highlight<'a> {
    pub(super) selection: &'a Selection,
    pub(super) search_match: bool,
}

#[derive(Clone, Copy)]
struct Point {
    file: usize,
    offset: usize,
}

#[derive(PartialEq)]
pub(super) struct PatchJump {
    file: zess_git::DiffTarget,
    side: SectionSource,
    cursors: Vec<zess_text::Cursor>,
    primary: usize,
    mode: zess_text::TextMode,
    anchor: Option<(zess_git::DiffTarget, usize)>,
    patch_selected: bool,
}

pub(super) struct DiffText {
    sections: MultiBuffer<Section>,
    active: usize,
    pub(super) layout: Layout,
    pub(super) side: SectionSource,
    patch_selection: Option<(Vec<zess_text::Cursor>, zess_text::TextMode)>,
    // Helix owns the full selection whenever both endpoints are in one document.
    other_anchor: Option<Point>,
    last_cursor: Option<usize>,
    pending_hunk: Option<usize>,
}

impl DiffText {
    pub(super) fn new(diff: &Diff, raw: Option<usize>) -> Option<Box<Self>> {
        let mut end = 0;
        let sections: Vec<_> = (0..diff.files.len())
            .map(|file| {
                let start = end;
                while diff.file_index(end) == Some(file) {
                    end += 1;
                }
                Section::new(diff, file, start..end)
            })
            .collect();
        let active = sections
            .iter()
            .position(|section| section.unified_rows > 0)?;
        let mut text = Box::new(Self {
            sections: MultiBuffer::new(sections),
            active,
            layout: Layout::Split,
            side: SectionSource::Current,
            patch_selection: None,
            other_anchor: None,
            last_cursor: None,
            pending_hunk: None,
        });
        text.goto_raw(raw);
        Some(text)
    }

    fn file_index(&self, raw: usize) -> usize {
        self.sections
            .documents()
            .partition_point(|section| section.raw.end <= raw)
    }

    fn source(&self) -> &Source {
        self.sections.documents()[self.active].source(self.side)
    }

    const fn opposite(&self) -> SectionSource {
        match self.side {
            SectionSource::Baseline => SectionSource::Current,
            SectionSource::Current => SectionSource::Baseline,
        }
    }

    pub(super) fn buffer(&self) -> &TextBuffer {
        &self.source().buffer
    }

    pub(super) fn jump(&self, diff: &Diff) -> PatchJump {
        let view = self.buffer().view(PREVIEW_VIEW);
        PatchJump {
            file: diff.files[self.active].target.clone(),
            side: self.side,
            cursors: self.buffer().selections(PREVIEW_VIEW),
            primary: view.selection().primary_index(),
            mode: view.text_mode(),
            anchor: self
                .other_anchor
                .map(|point| (diff.files[point.file].target.clone(), point.offset)),
            patch_selected: self.patch_selected(),
        }
    }

    pub(super) fn restore_jump(&mut self, diff: &Diff, jump: &PatchJump) -> bool {
        let file_index = |target: &zess_git::DiffTarget| {
            diff.files.iter().position(|file| file.target == *target)
        };
        let Some(file) = file_index(&jump.file) else {
            return false;
        };
        let source = self.sections.documents()[file].source(jump.side);
        if jump
            .cursors
            .iter()
            .any(|cursor| cursor.row.max(cursor.anchor_row) >= source.raw.len())
        {
            return false;
        }
        let anchor = if let Some((target, offset)) = &jump.anchor {
            let Some(file) = file_index(target) else {
                return false;
            };
            Some(Point {
                file,
                offset: *offset,
            })
        } else {
            None
        };
        self.focus(file, jump.side);
        self.other_anchor = anchor;
        let buffer = self.buffer_mut();
        buffer.set_selections(PREVIEW_VIEW, &jump.cursors, jump.primary);
        buffer
            .set_text_mode(PREVIEW_VIEW, jump.mode.clone())
            .expect("the jump captured a read-only preview mode");
        self.patch_selection = None;
        if jump.patch_selected {
            self.mark_patch_selection();
        }
        self.last_cursor = None;
        true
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
            self.active = self.file_index(raw);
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
        if let Some(anchor) = previous.other_anchor {
            let old_sections = previous.sections.documents();
            let start = anchor.file.min(previous.active);
            let end = anchor.file.max(previous.active);
            let Some(first) = self.active.checked_sub(previous.active - start) else {
                return false;
            };
            let Some(sections) = self.sections.documents().get(first..=first + (end - start))
            else {
                return false;
            };
            for (current, prior) in sections.iter().zip(&old_sections[start..=end]) {
                let current = &current.source(self.side).raw;
                let prior = &prior.source(self.side).raw;
                if current.len() != prior.len()
                    || !current
                        .iter()
                        .zip(prior)
                        .all(|(&row, &original)| new.same_source_row(row, old, original))
                {
                    return false;
                }
            }
            self.other_anchor = Some(Point {
                file: first + (anchor.file - start),
                offset: anchor.offset,
            });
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

    pub(super) fn buffer_mut(&mut self) -> &mut TextBuffer {
        let section = &mut self.sections.documents_mut()[self.active];
        match self.side {
            SectionSource::Baseline => &mut section.before.buffer,
            SectionSource::Current => &mut section.after.buffer,
        }
    }

    pub(super) fn poll_syntax(&mut self) -> bool {
        let mut changed = false;
        for section in self.sections.documents_mut() {
            changed |= section.before.buffer.poll_syntax() | section.after.buffer.poll_syntax();
        }
        changed
    }

    pub(super) fn split(&self, diff: &Diff) -> anyhow::Result<Box<Self>> {
        let mut copy = Self::new(diff, self.cursor_raw_row())
            .expect("a preview with source text still has selectable patch rows");
        copy.side = self.side;
        copy.other_anchor = self.other_anchor;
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

    pub(super) fn focus_side(&mut self, side: SectionSource) -> bool {
        if self.side == side {
            return false;
        }
        let line = self.buffer().view(PREVIEW_VIEW).cursor().0;
        let Some(&display) = self.source().display(self.layout).get(line) else {
            return false;
        };
        let target = self.sections.documents()[self.active].source(side);
        if target.raw.is_empty() {
            return false;
        }
        let line = target
            .display(self.layout)
            .partition_point(|&row| row < display)
            .min(target.raw.len() - 1);
        self.focus(self.active, side);
        self.buffer_mut().goto_line(PREVIEW_VIEW, line);
        self.patch_selection = None;
        true
    }

    pub(super) fn goto_raw(&mut self, raw: Option<usize>) {
        self.pending_hunk = None;
        self.other_anchor = None;
        if let Some(row) = raw {
            self.active = self.file_index(row);
            if self.source().raw.binary_search(&row).is_err() {
                self.side = self.opposite();
            }
        } else if self.source().raw.is_empty() {
            self.side = self.opposite();
        }
        let line = raw
            .and_then(|r| self.source().raw.binary_search(&r).ok())
            .unwrap_or(0);
        self.buffer_mut().goto_line(PREVIEW_VIEW, line);
        self.mark_patch_selection();
        self.last_cursor = None;
    }

    fn mark_patch_selection(&mut self) {
        let cursors = self.buffer().selections(PREVIEW_VIEW);
        if self.other_anchor.is_some()
            || cursors.iter().any(|cursor| {
                self.selected_rows(cursor)
                    .is_some_and(|rows| rows.windows(2).any(|pair| pair[1] != pair[0] + 1))
            })
        {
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

    pub(super) fn has_explicit_selection(&self) -> bool {
        self.other_anchor.is_some()
            || crate::pages::live_diff::has_explicit_selection(self.buffer(), PREVIEW_VIEW)
    }

    fn selected_rows(&self, cursor: &zess_text::Cursor) -> Option<&[usize]> {
        let start = cursor.row.min(cursor.anchor_row);
        let end = cursor.row.max(cursor.anchor_row);
        self.source().raw.get(start..=end)
    }

    pub(super) fn selected_lines(
        &self,
        diff: &Diff,
        selection: &Selection,
    ) -> Result<SelectedLines> {
        ensure!(
            self.other_anchor.is_none(),
            "Select consecutive lines from one file and one side of the diff"
        );
        if self.patch_selected() {
            let row = selection.row().context("Select a source line")?;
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
            .context("Select source lines")?;
        self.quote_rows(diff, rows.iter().copied())
    }

    fn quote_rows(
        &self,
        diff: &Diff,
        mut rows: impl Iterator<Item = usize>,
    ) -> Result<SelectedLines> {
        let first = rows.next().context("Select a source line")?;
        let source = match diff.source.as_ref().context("No Git source revision")? {
            DiffSource::Commit { .. } => {
                let line = diff
                    .commit_line(first, Some(self.side))
                    .context("No source for this revision")?;
                SourceRevision::Commit {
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
                    (DiffSide::Staged, SectionSource::Baseline) => SourceRevision::Head { path },
                    (DiffSide::Staged, SectionSource::Current)
                    | (DiffSide::Unstaged, SectionSource::Baseline) => SourceRevision::Index {
                        path,
                        representation: IndexRepresentation::Blob,
                    },
                    (DiffSide::Unstaged, SectionSource::Current) => {
                        SourceRevision::Worktree { path }
                    }
                }
            }
        };
        let line = |row: usize| match self.side {
            SectionSource::Baseline => diff.index.rows[row].old_line,
            SectionSource::Current => diff.index.rows[row].new_line,
        };
        let start_line = line(first).context("No source on this side of the diff")?;
        let mut quote = SelectedLines {
            source,
            start_line,
            end_line: start_line,
            code: String::new(),
        };
        for (offset, row) in std::iter::once(first).chain(rows).enumerate() {
            ensure!(offset < SelectedLines::MAX_LINES, "Too many lines to quote");
            ensure!(
                diff.file_index(row) == diff.file_index(first)
                    && line(row) == Some(start_line + offset),
                "Select consecutive lines from one file and one side of the diff"
            );
            let text = diff
                .source_text(row)
                .context("No source text on this row")?;
            ensure!(
                quote.code.len() + text.len() <= SelectedLines::MAX_BYTES,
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

    fn layout_rows(&self) -> SectionLayout<impl Fn(usize) -> usize + '_> {
        let sections = self.sections.documents();
        SectionLayout::new(sections.len(), move |file| sections[file].rows(self.layout))
    }

    // The compact single-file preview omits the file header.
    fn origin(&self) -> SectionPosition {
        SectionPosition {
            file: 0,
            row: usize::from(self.sections.documents().len() == 1),
        }
    }

    fn position(&self, row: usize) -> SectionPosition {
        self.layout_rows()
            .shifted(self.origin(), isize::try_from(row).unwrap_or(isize::MAX))
    }

    fn cursor_row(&self) -> Option<usize> {
        let source = self.source();
        let line = source.buffer.view(PREVIEW_VIEW).cursor().0;
        let cursor = SectionPosition {
            file: self.active,
            row: source.display(self.layout).get(line)? + 1,
        };
        self.layout_rows()
            .offset(self.origin(), cursor, usize::MAX)
            .map(isize::unsigned_abs)
    }

    pub(super) fn visible_target(&self, diff: &Diff, visible: Range<usize>) -> Option<usize> {
        if self.cursor_row().is_some_and(|row| visible.contains(&row)) {
            return None;
        }
        let area = PreviewArea {
            x: 0,
            y: 0,
            width: 0,
            height: visible.len(),
        };
        let sections = self
            .layout_rows()
            .visible(self.position(visible.start), area);
        for section in sections {
            let rows = section.first_display_row..section.first_display_row + section.body.height;
            for side in [self.side, self.opposite()] {
                let source = self.sections.documents()[section.file].source(side);
                let raw = &source.raw[source.visible(self.layout, &rows)];
                if !raw.is_empty() {
                    return raw
                        .iter()
                        .copied()
                        .find(|&row| diff.index.rows[row].block.is_some())
                        .or_else(|| raw.get(raw.len() / 2).copied());
                }
            }
        }
        None
    }

    pub(super) fn hit(&self, area: PreviewArea, x: usize, row: usize) -> Option<PatchHit> {
        let position = self.position(row);
        let section = &self.sections.documents()[position.file];
        let row = position.row.checked_sub(1)?;
        let hit = |side| {
            let source = section.source(side);
            let line = source.display(self.layout).binary_search(&row).ok()?;
            Some(PatchHit {
                raw: source.raw[line],
                side: Some(side),
            })
        };
        if self.layout == Layout::Unified {
            return hit(self.side).or_else(|| hit(self.opposite()));
        }
        let (left, right) = area.split_preview();
        if x < left.x + left.width {
            hit(SectionSource::Baseline)
        } else if x >= right.x {
            hit(SectionSource::Current)
        } else {
            None
        }
    }

    pub(super) fn select_at(
        &mut self,
        hit: PatchHit,
        position: Option<usize>,
        extend: bool,
    ) -> bool {
        let (Some(side), Some(position)) = (hit.side, position) else {
            return false;
        };
        if extend && self.side != side {
            return false;
        }
        let anchor = extend.then(|| self.anchor());
        let file = self.file_index(hit.raw);
        self.focus(file, side);
        self.select_point(anchor, position);
        self.mark_patch_selection();
        true
    }

    pub(super) fn reveal_hunk(&mut self, block: usize) {
        self.pending_hunk = Some(block);
        self.buffer_mut().reveal_jump(PREVIEW_VIEW);
    }

    fn hunk_offset(&self, diff: &Diff, block: usize, height: usize) -> usize {
        let block = &diff.index.blocks[block];
        let section = &self.sections.documents()[self.active];
        let source = self.source();
        let cursor = source.display(self.layout)[source.buffer.view(PREVIEW_VIEW).cursor().0];
        let mut rows = cursor..cursor + 1;
        for side in [&section.before, &section.after] {
            let start = side.raw.partition_point(|row| row < block.start());
            let end = side.raw.partition_point(|row| row <= block.end());
            if start < end {
                let display = side.display(self.layout);
                rows.start = rows.start.min(display[start]);
                rows.end = rows.end.max(display[end - 1] + 1);
            }
        }
        zess_ui::jump_cursor_offset(height, rows.len(), cursor - rows.start)
    }

    pub(super) fn display_len(&self) -> usize {
        let layout = self.layout_rows();
        (0..self.sections.documents().len())
            .map(|file| layout.rows(file))
            .sum::<usize>()
            - self.origin().row
    }

    pub(super) fn render(
        &mut self,
        diff: &Diff,
        viewport: &mut PreviewViewport,
        focus: bool,
        highlight: Highlight<'_>,
        follow: bool,
        (options, numbers): (Option<&Value>, LineNumbers),
    ) -> RenderResult {
        let cursor = self.cursor_row();
        let len = self.display_len();
        let height = viewport.height;
        if height > 0
            && let Some(row) = cursor
        {
            let hunk = self.pending_hunk.take();
            if self.buffer().view(PREVIEW_VIEW).jump_pending() {
                let offset = match hunk {
                    Some(block)
                        if self.cursor_raw_row() == Some(*diff.index.blocks[block].start()) =>
                    {
                        self.hunk_offset(diff, block, height)
                    }
                    _ => zess_ui::jump_cursor_offset(height, 1, 0),
                };
                viewport.scroll = row.saturating_sub(offset);
            } else if (follow || focus && self.last_cursor.is_some()) && self.last_cursor != cursor
            {
                let limit = len.saturating_sub(height).max(viewport.scroll);
                viewport.scroll = scroll_with_margin(viewport.scroll, row, height, 5).min(limit);
            } else if follow {
                viewport.scroll = scroll_with_margin(viewport.scroll, row, height, 0);
            }
            self.last_cursor = cursor;
        }
        viewport.scroll = viewport.scroll.min(len.saturating_sub(1));
        let area = PreviewArea {
            x: 0,
            y: 0,
            width: viewport.width,
            height: viewport.height,
        };
        let mut render = RenderResult {
            scroll: viewport.scroll,
            cursor: None,
            source_lines: Vec::new(),
            rows: Vec::with_capacity(viewport.height.min(len)),
            hit_positions: Vec::with_capacity(viewport.height.min(len)),
        };
        let visible = self
            .layout_rows()
            .visible(self.position(viewport.scroll), area);
        let highlight = (focus && self.patch_selected()).then_some(highlight);
        let (left, right) = match self.layout {
            Layout::Split => area.split_preview(),
            Layout::Unified => (area, area),
        };
        for part in visible {
            if part.header.is_some() {
                render
                    .rows
                    .push(header(&diff.files[part.file].target.path, area.width));
                render.hit_positions.push(Vec::new());
            }
            if part.body.height == 0 {
                continue;
            }
            let selection = self.section_selection(part.file);
            let section = &mut self.sections.documents_mut()[part.file];
            let mut body = RenderResult {
                scroll: part.first_display_row,
                cursor: None,
                source_lines: Vec::new(),
                rows: vec![FrameRow::default(); part.body.height],
                hit_positions: vec![Vec::new(); part.body.height],
            };
            let paint = PatchPaint {
                diff,
                projection: &section.projection,
                layout: self.layout,
                side: self.side,
                highlight,
                selection,
                active: part.file == self.active,
                options,
                numbers,
            };
            paint.column(
                &mut section.before,
                SectionSource::Baseline,
                left,
                focus,
                &mut body,
            );
            if self.layout == Layout::Split {
                for row in &mut body.rows {
                    row.spans.push(span("│", "ui.window"));
                }
            }
            paint.column(
                &mut section.after,
                SectionSource::Current,
                right,
                focus,
                &mut body,
            );
            if let Some((x, y)) = body.cursor {
                render.cursor = u16::try_from(part.body.y + usize::from(y))
                    .ok()
                    .map(|y| (x, y));
            }
            render.rows.extend(body.rows);
            render.hit_positions.extend(body.hit_positions);
        }
        viewport.horizontal_scroll = self.buffer().view(PREVIEW_VIEW).horizontal_scroll();
        render
    }
}

struct PatchPaint<'a> {
    diff: &'a Diff,
    projection: &'a PatchProjection,
    layout: Layout,
    side: SectionSource,
    selection: Option<Range<usize>>,
    active: bool,
    highlight: Option<Highlight<'a>>,
    options: Option<&'a Value>,
    numbers: LineNumbers,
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
        let focused = focused && self.side == side && (self.active || self.selection.is_some());
        let layout =
            DiffRowLayout::new(area.width, self.options, Some(self.diff.line_number_width))
                .with_change_gutter();
        let visible = source.visible(
            self.layout,
            &(render.scroll..render.scroll + render.rows.len()),
        );
        let lines = render_lines(
            &mut source.buffer,
            PREVIEW_VIEW,
            layout.body_width(),
            visible.clone(),
            focused,
            self.selection
                .as_ref()
                .filter(|_| focused)
                .map(std::slice::from_ref),
        );
        if let Some((x, y)) = lines.cursor.filter(|_| focused && self.active)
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
                let ranges = self.projection.inline(raw, line, change);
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
            let number = if self.active && self.side == side {
                number.map(|absolute| self.numbers.number_at(absolute, line))
            } else {
                number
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
        if self.layout == Layout::Split {
            self.fill_gaps(side, &layout, area, marker, render);
        }
    }

    fn fill_gaps(
        &self,
        side: SectionSource,
        layout: &DiffRowLayout,
        area: PreviewArea,
        marker: Option<HunkMarker>,
        render: &mut RenderResult,
    ) {
        let filler = diff_filler_char(self.options);
        let change = match side {
            SectionSource::Baseline => ChangedLine::Deleted,
            SectionSource::Current => ChangedLine::Added,
        };
        let style = Some(change.with_marker(marker));
        for (offset, interior) in self.projection.gaps(side, render.scroll, render.rows.len()) {
            let row = &mut render.rows[offset];
            if interior {
                let body = vec![diff_filler(filler, layout.body_width(), style)];
                row.spans
                    .extend(layout.decorate(body, None, style, false).spans);
            } else {
                row.spans.push(diff_filler(filler, area.width, None));
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct PatchHit {
    pub(super) raw: usize,
    pub(super) side: Option<SectionSource>,
}
