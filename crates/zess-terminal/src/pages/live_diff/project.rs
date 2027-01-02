use super::*;
use crate::multi_buffer::{LinePositions, render_lines};
use zess_plugin::ProjectDiffFoldCommand;
use zess_protocol::workspace_view::SectionPosition;

#[cfg(test)]
mod tests;
mod wrap;

#[derive(Clone, Copy)]
pub(super) struct SectionRow {
    pub(super) replacement_start: Option<usize>,
    pub(super) original: Option<usize>,
    pub(super) current: Option<usize>,
    changed: bool,
    continuation: bool,
    padding: Option<(SectionSource, usize)>,
    hunk: Option<usize>,
    pub(super) interior_gap: bool,
}

impl SectionRow {
    fn at(changes: &[AlignedChange], row: usize, layout: Layout) -> Self {
        Self::project(changes, &[], row, layout)
    }

    pub(super) fn project(
        changes: &[AlignedChange],
        hunks: &[AlignedChange],
        row: usize,
        layout: Layout,
    ) -> Self {
        let next = changes.partition_point(|change| match layout {
            Layout::Unified => change.display.end <= row,
            Layout::Split => change.split.end <= row,
        });
        let aligned = changes.get(next).filter(|change| match layout {
            Layout::Unified => change.display.contains(&row),
            Layout::Split => change.split.contains(&row),
        });
        let replacement_start = aligned
            .filter(|change| section_diff::is_replacement(&change.lines))
            .map(|change| change.lines.original.start);
        let (original, current, changed) = match (layout, aligned) {
            (Layout::Unified, _) => {
                let unified = UnifiedRow::at(changes, row);
                let changed = !matches!(
                    unified,
                    UnifiedRow::Current {
                        original: Some(_),
                        ..
                    }
                );
                (unified.original(), unified.current(), changed)
            }
            (Layout::Split, Some(change)) => {
                let offset = row - change.split.start;
                (
                    change.lines.original.clone().nth(offset),
                    change.lines.modified.clone().nth(offset),
                    true,
                )
            }
            (Layout::Split, None) => {
                let (original, current, end) = next.checked_sub(1).map_or((0, 0, 0), |i| {
                    let change = &changes[i];
                    (
                        change.lines.original.end,
                        change.lines.modified.end,
                        change.split.end,
                    )
                });
                let offset = row - end;
                (Some(original + offset), Some(current + offset), false)
            }
        };

        // A pair can look unchanged after realignment and still belong to the original hunk.
        let hunk = match (original, current) {
            (Some(line), _) => section_hunk_index(hunks, SectionSource::Baseline, line),
            (None, Some(line)) => section_hunk_index(hunks, SectionSource::Current, line),
            (None, None) => None,
        };
        // A missing side has consumed all its lines in this aligned run. Its end
        // is the insertion point between the two surrounding source lines.
        let interior_gap = match (layout, aligned, hunk) {
            (Layout::Split, Some(run), Some(index)) => {
                let block = &hunks[index].lines;
                let inside = |at, lines: &Range<usize>| lines.start < at && at < lines.end;
                original.is_none() && inside(run.lines.original.end, &block.original)
                    || current.is_none() && inside(run.lines.modified.end, &block.modified)
            }
            _ => false,
        };
        Self {
            replacement_start,
            continuation: false,
            padding: None,
            hunk,
            interior_gap,
            original,
            current,
            changed,
        }
    }
}

pub(super) fn section_hunk_index(
    hunks: &[AlignedChange],
    source: SectionSource,
    line: usize,
) -> Option<usize> {
    let index =
        hunks.partition_point(|change| source.comparison_ranges(&change.lines).0.end <= line);
    let (lines, _) = source.comparison_ranges(&hunks.get(index)?.lines);
    lines.contains(&line).then_some(index)
}

#[derive(Clone)]
struct SectionFold {
    original: Range<usize>,
    modified_start: usize,
    split_start: usize,
    unified_start: usize,
    hidden_before: usize,
    open: bool,
}

impl SectionFold {
    const fn start(&self, layout: Layout) -> usize {
        match layout {
            Layout::Split => self.split_start,
            Layout::Unified => self.unified_start,
        }
    }

    fn source_lines(&self, baseline: bool) -> Range<usize> {
        if baseline {
            self.original.clone()
        } else {
            self.modified_start..self.modified_start + self.original.len()
        }
    }

    fn hidden_rows(&self) -> usize {
        if self.open {
            0
        } else {
            self.original.len() - 1
        }
    }

    const fn display_row(&self, layout: Layout) -> usize {
        self.start(layout) - self.hidden_before
    }
}

#[derive(Clone, Default)]
pub(super) struct SectionFolds {
    folds: Vec<SectionFold>,
    wrapping: Option<Rc<wrap::Wrapping>>,
    default_open: bool,
    cursor: FoldCursor,
    // Only a cursor shown on a source line can anchor context across an edit.
    visible_cursor_version: Option<u64>,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum FoldCursor {
    #[default]
    Visible,
    Marker(bool, usize),
    // The fold at this index closes again when the cursor leaves it.
    Revealed(usize),
}

struct EditCursors {
    source: SectionSource,
    lines: Vec<usize>,
}

impl SectionFolds {
    fn rebuild(
        &mut self,
        comparison: &PublishedDiff,
        document: &TextBuffer,
        anchor: SectionSource,
        edit: Option<&EditCursors>,
    ) {
        const CONTEXT: usize = 3;
        const MINIMUM_FOLD: usize = 3;

        let overrides = self.overrides(anchor);
        self.folds.clear();
        let changes = comparison.changes.as_ref();
        let projected = comparison.split_changes();
        let old_lines = comparison.index.line_count();
        let current_lines = document.line_count();
        let old_end = if let Some(last) = changes.last() {
            old_lines.min(
                last.lines.original.end + current_lines.saturating_sub(last.lines.modified.end),
            )
        } else {
            old_lines.min(current_lines)
        };
        let mut previous_original_end = 0;
        let mut previous_modified_end = 0;
        let mut preceding_context = 0;
        for (index, (next_start, following_context)) in changes
            .iter()
            .map(|change| (change.lines.original.start, CONTEXT))
            .chain(std::iter::once((old_end, 0)))
            .enumerate()
        {
            let original = previous_original_end + preceding_context
                ..next_start.saturating_sub(following_context);
            let mut push_fold = |original: Range<usize>| {
                if original.len() < MINIMUM_FOLD {
                    return;
                }
                let offset = original.start - previous_original_end;
                self.folds.push(SectionFold {
                    modified_start: previous_modified_end + offset,
                    split_start: section_source_row(projected, Layout::Split, original.start, true),
                    unified_start: section_source_row(
                        projected,
                        Layout::Unified,
                        original.start,
                        true,
                    ),
                    original,
                    hidden_before: 0,
                    open: self.default_open,
                });
            };

            // A vanished hunk can join two closed folds around the edit. Preserve
            // the cursor's context without opening the entire unchanged interval.
            let mut start = original.start;
            if let Some(edit) = edit {
                let first_line = match edit.source {
                    SectionSource::Baseline => original.start,
                    SectionSource::Current => previous_modified_end + preceding_context,
                };
                let end = first_line + original.len();
                let first = edit
                    .lines
                    .partition_point(|&line| line + CONTEXT < first_line);
                for &line in &edit.lines[first..] {
                    let from = line.saturating_sub(CONTEXT).max(first_line);
                    if from >= end {
                        break;
                    }
                    let to = (line + CONTEXT + 1).min(end);
                    let before = from - first_line;
                    let after = to - first_line;
                    push_fold(start..original.start + before);
                    start = original.start + after;
                }
            }
            push_fold(start..original.end);
            if let Some(change) = changes.get(index) {
                previous_original_end = change.lines.original.end;
                previous_modified_end = change.lines.modified.end;
                preceding_context = CONTEXT;
            }
        }
        self.restore_overrides(anchor, &overrides);
    }

    fn overrides(&self, source: SectionSource) -> Vec<Range<usize>> {
        self.folds
            .iter()
            .enumerate()
            .filter(|(index, fold)| {
                let manually_open = fold.open && self.cursor != FoldCursor::Revealed(*index);
                manually_open != self.default_open
            })
            .map(|(_, fold)| fold.source_lines(source == SectionSource::Baseline))
            .collect()
    }

    fn restore_overrides(&mut self, source: SectionSource, mut overrides: &[Range<usize>]) {
        self.cursor = FoldCursor::Visible;
        for fold in &mut self.folds {
            let lines = fold.source_lines(source == SectionSource::Baseline);
            while overrides
                .first()
                .is_some_and(|range| range.end <= lines.start)
            {
                overrides = &overrides[1..];
            }
            // A removed hunk can merge several folds. An override for one of
            // them must not extend across the newly unchanged lines.
            let overridden = overrides
                .first()
                .is_some_and(|range| range.start <= lines.start && lines.end <= range.end);
            fold.open = self.default_open != overridden;
        }
        self.reproject(0);
    }

    fn hidden_rows(&self) -> usize {
        self.folds
            .last()
            .map_or(0, |fold| fold.hidden_before + fold.hidden_rows())
    }

    fn raw_row(&self, layout: Layout, display: usize) -> Result<usize, usize> {
        let preceding = self
            .folds
            .partition_point(|fold| fold.display_row(layout) < display);
        if self
            .folds
            .get(preceding)
            .is_some_and(|fold| !fold.open && fold.display_row(layout) == display)
        {
            return Err(preceding);
        }
        let hidden = preceding.checked_sub(1).map_or(0, |index| {
            let fold = &self.folds[index];
            fold.hidden_before + fold.hidden_rows()
        });
        Ok(display + hidden)
    }

    fn display_row(&self, layout: Layout, raw: usize) -> usize {
        let preceding = self.folds.partition_point(|fold| fold.start(layout) <= raw);
        preceding.checked_sub(1).map_or(raw, |index| {
            let fold = &self.folds[index];
            raw - fold.hidden_before - (raw - fold.start(layout)).min(fold.hidden_rows())
        })
    }

    fn source_distance(
        &self,
        baseline: bool,
        row: usize,
        count: usize,
        lines: usize,
        down: bool,
    ) -> usize {
        self.distance(row, count, lines, down, |fold| fold.source_lines(baseline))
    }

    fn distance(
        &self,
        row: usize,
        count: usize,
        lines: usize,
        down: bool,
        bounds: impl Fn(&SectionFold) -> Range<usize>,
    ) -> usize {
        if down {
            let mut target = row.saturating_add(count);
            let first = self.folds.partition_point(|fold| bounds(fold).end <= row);
            for fold in &self.folds[first..] {
                let hidden = bounds(fold);
                if target < hidden.start {
                    break;
                }
                if fold.open {
                    continue;
                }
                if hidden.end >= lines {
                    target = hidden.start.saturating_sub(1);
                    break;
                }
                target = target.saturating_add(hidden.end - row.max(hidden.start));
            }
            target.min(lines - 1).saturating_sub(row)
        } else {
            let mut target = row.saturating_sub(count);
            let end = self.folds.partition_point(|fold| bounds(fold).start < row);
            for fold in self.folds[..end].iter().rev() {
                let hidden = bounds(fold);
                if target >= hidden.end {
                    break;
                }
                if fold.open {
                    continue;
                }
                if hidden.start == 0 {
                    target = hidden.end.min(row);
                    break;
                }
                target = target.saturating_sub(row.min(hidden.end) - hidden.start);
            }
            row - target
        }
    }

    fn reproject(&mut self, start: usize) {
        self.wrapping = None;
        let mut hidden = self.folds.get(start).map_or(0, |fold| fold.hidden_before);
        for fold in &mut self.folds[start..] {
            fold.hidden_before = hidden;
            hidden += fold.hidden_rows();
        }
    }

    fn set_open(&mut self, index: usize, open: bool) {
        if self.cursor == FoldCursor::Revealed(index) {
            self.cursor = FoldCursor::Visible;
        }
        self.folds[index].open = open;
        self.reproject(index);
    }

    fn cursor_fold(&self, baseline: bool, line: usize) -> Option<usize> {
        let index = self
            .folds
            .partition_point(|fold| fold.source_lines(baseline).end <= line);
        self.folds
            .get(index)?
            .source_lines(baseline)
            .contains(&line)
            .then_some(index)
    }

    fn clear_reveal(&mut self) {
        if let FoldCursor::Revealed(index) = self.cursor {
            self.set_open(index, false);
        }
    }

    fn reveal(&mut self, index: Option<usize>) {
        if let Some(index) = index
            && self.cursor == FoldCursor::Revealed(index)
        {
            return;
        }
        self.clear_reveal();
        if let Some(index) = index
            && !self.folds[index].open
        {
            self.set_open(index, true);
            self.cursor = FoldCursor::Revealed(index);
        } else {
            self.cursor = FoldCursor::Visible;
        }
    }

    fn set_all_open(&mut self, open: bool) {
        self.default_open = open;
        self.cursor = FoldCursor::Visible;
        for fold in &mut self.folds {
            fold.open = open;
        }
        self.reproject(0);
    }
}

#[derive(Clone, Copy)]
pub(crate) struct SectionViewport {
    pub(crate) body: PreviewArea,
    pub(crate) first_display_row: usize,
    pub(crate) layout: Layout,
    pub(crate) file_side: Option<DiffSide>,
    pub(crate) filler_char: char,
    pub(crate) line_numbers: LineNumbers,
}

#[derive(Default)]
struct SectionNumbers {
    original: LinePositions,
    current: LinePositions,
    numbering: LineNumbers,
}

struct Columns {
    old_area: PreviewArea,
    current_area: PreviewArea,
    old_gutter: usize,
    current_gutter: usize,
}

impl Columns {
    fn new(body: PreviewArea, layout: Layout, old: usize, current: usize, logical: usize) -> Self {
        let (old_area, current_area) = match layout {
            Layout::Split => body.split_preview(),
            Layout::Unified => (body, body),
        };
        let digits_for = |lines| {
            logical.max(if layout == Layout::Split {
                lines
            } else {
                old.max(current)
            })
        };
        Self {
            old_area,
            current_area,
            old_gutter: gutter_width(digits_for(old), old_area.width),
            current_gutter: gutter_width(digits_for(current), current_area.width),
        }
    }

    const fn widths(&self) -> [usize; 2] {
        [
            self.old_area.width - self.old_gutter,
            self.current_area.width - self.current_gutter,
        ]
    }
}

impl SectionViewport {
    const fn display_rows(self) -> Range<usize> {
        self.first_display_row..self.first_display_row + self.body.height
    }

    const fn screen_y(self, offset: usize) -> usize {
        self.body.y + offset
    }

    fn project_rows(self, editor: &Editor, current_lines: usize) -> Vec<Result<SectionRow, usize>> {
        let changes = editor.section_changes(self.layout);
        let hunks = if editor.has_comparison() {
            &editor.published.changes[..]
        } else {
            &[]
        };
        let wrapping = editor.wrapping(self.layout);
        self.display_rows()
            .map(|display_row| {
                let raw = editor.section_raw_row(self.layout, display_row)?;
                let mut row = SectionRow::project(changes, hunks, raw, self.layout);
                row.original = row
                    .original
                    .filter(|&line| line < editor.published.index.line_count());
                row.current = row.current.filter(|&line| line < current_lines);
                if let Some(wrap) = wrapping {
                    wrap.project(display_row, &mut row);
                    // Padding starts after the shorter side's last fragment. Keep its
                    // tint only if another source line follows it in this hunk.
                    if let (Some((side, line)), Some(index)) = (row.padding, row.hunk) {
                        let (lines, _) = side.comparison_ranges(&hunks[index].lines);
                        row.interior_gap = line + 1 < lines.end;
                    }
                }
                Ok(row)
            })
            .collect()
    }

    fn source_cursor(
        self,
        rendered: &RenderResult,
        text_x: usize,
        rows: &[Result<SectionRow, usize>],
        source: impl Fn(&SectionRow) -> Option<usize>,
    ) -> Option<(u16, u16)> {
        let (x, y) = rendered.cursor?;
        let (offset, _) = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.as_ref().ok().and_then(&source).is_some())
            .nth(usize::from(y))?;
        Some((
            u16::try_from(text_x + usize::from(x)).ok()?,
            u16::try_from(self.screen_y(offset)).ok()?,
        ))
    }

    fn folded_cursor(
        self,
        display_row: usize,
        rows: &[Result<SectionRow, usize>],
    ) -> Option<(u16, u16)> {
        let offset = display_row.checked_sub(self.first_display_row)?;
        rows.get(offset)?.as_ref().err()?;
        Some((
            u16::try_from(self.body.x).ok()?,
            u16::try_from(self.screen_y(offset)).ok()?,
        ))
    }
}

impl Layout {
    pub(crate) fn set_or_toggle(&mut self, layout: Option<Self>) -> bool {
        let next = layout.unwrap_or(match self {
            Self::Unified => Self::Split,
            Self::Split => Self::Unified,
        });
        if *self == next {
            return false;
        }
        *self = next;
        true
    }

    pub(crate) const fn at_width(self, width: usize) -> Self {
        if width < 24 { Self::Unified } else { self }
    }
}

fn section_source_row(
    changes: &[AlignedChange],
    layout: Layout,
    line: usize,
    baseline: bool,
) -> usize {
    if layout == Layout::Unified {
        return display_row(changes, line, baseline);
    }
    let source = |change: &AlignedChange| {
        if baseline {
            change.lines.original.clone()
        } else {
            change.lines.modified.clone()
        }
    };
    let next = changes.partition_point(|change| source(change).end <= line);
    if let Some(change) = changes.get(next)
        && source(change).contains(&line)
    {
        let offset = line - source(change).start;
        return change.split.start + offset;
    }
    next.checked_sub(1).map_or(line, |i| {
        let change = &changes[i];
        let offset = line - source(change).end;
        change.split.end + offset
    })
}

pub(crate) enum SectionSelection {
    Source {
        source: SectionSource,
        range: Range<usize>,
    },
    Unified {
        layout: Layout,
        original: Option<Range<usize>>,
        current: Option<Range<usize>>,
    },
}

fn context_selection(
    source: SectionSource,
    selection: &Range<usize>,
    baseline: &TextBuffer,
    current: &TextBuffer,
    rows: &[Result<SectionRow, usize>],
) -> Vec<Range<usize>> {
    let mut mapped = Vec::new();
    for row in rows.iter().filter_map(|row| row.as_ref().ok()) {
        let (Some(original_line), Some(current_line)) = (row.original, row.current) else {
            continue;
        };
        if row.changed {
            continue;
        }
        let (text, line, other, other_line) = match source {
            SectionSource::Baseline => (baseline, original_line, current, current_line),
            SectionSource::Current => (current, current_line, baseline, original_line),
        };
        if line >= text.line_count() || other_line >= other.line_count() {
            continue;
        }
        let start = text.line_to_char(line);
        let end = text.line_to_char(line + 1);
        let selected_start = start.max(selection.start);
        let selected_end = end.min(selection.end);
        if selected_start >= selected_end {
            continue;
        }

        let relative_start = selected_start - start;
        let relative_end = selected_end - start;
        let other_start = other.line_to_char(other_line);
        let range = other_start + relative_start..other_start + relative_end;
        if mapped.last() != Some(&range) {
            mapped.push(range);
        }
    }
    mapped
}

enum StagedComparison {
    Published { shared_rows: bool },
    Optimistic(u64),
    Confirmed,
}

pub(crate) struct CombinedSection {
    pub(crate) editor: Editor,
    staged: StagedComparison,
}

impl CombinedSection {
    pub(crate) fn render(
        &mut self,
        frame: &mut Frame,
        documents: &mut Documents,
        viewport: SectionViewport,
        section_focused: bool,
        selection: Option<&SectionSelection>,
    ) {
        self.editor
            .render_section(frame, documents, viewport, section_focused, selection);
    }

    pub(crate) fn matches_sources(&self, staged: &Editor, unstaged: &Editor) -> bool {
        matches!(self.staged, StagedComparison::Published { .. })
            && staged.shares_index(unstaged)
            && self
                .editor
                .published
                .combined
                .as_ref()
                .is_some_and(|combined| {
                    Rc::ptr_eq(&combined.unstaged.changes, &unstaged.published.changes)
                        && Rc::ptr_eq(&combined.staged.changes, &staged.published.changes)
                })
            && unstaged.pending_baseline.is_none()
            && unstaged.optimistic_index().is_none()
    }

    pub(crate) const fn shares_patch_rows(&self) -> bool {
        matches!(
            self.staged,
            StagedComparison::Published {
                shared_rows: true,
                ..
            }
        )
    }

    pub(crate) const fn is_optimistic(&self) -> bool {
        !matches!(self.staged, StagedComparison::Published { .. })
    }

    pub(crate) fn retain_worktree(unstaged: &mut Editor, documents: &Documents) -> Option<Self> {
        let Source::Worktree(identity) = &unstaged.source else {
            return None;
        };
        if !unstaged.section_layout_ready(documents) || unstaged.optimistic_index().is_some() {
            return None;
        }
        let mut replacement = Editor::new_comparison(
            unstaged.pane,
            unstaged.target.clone(),
            Source::Worktree(identity.clone()),
            &unstaged.published.index.text(),
        );
        replacement.published.publish(
            documents.text(unstaged.pane.buffer_id)?,
            unstaged.pane.view_id,
            unstaged.published.changes.clone(),
        );
        replacement.comparison_lines = unstaged.comparison_lines.clone();
        replacement.filtered_head = unstaged.filtered_head.take();
        replacement.section_folds = unstaged.section_folds.clone();
        replacement.published.section_diff = unstaged.published.section_diff.clone();
        let editor = std::mem::replace(unstaged, replacement);
        Some(Self {
            staged: StagedComparison::Confirmed,
            editor,
        })
    }

    pub(crate) fn confirm_stage(&mut self) {
        self.staged = StagedComparison::Confirmed;
    }

    pub(crate) const fn stage_confirmed(&self) -> bool {
        matches!(self.staged, StagedComparison::Confirmed)
    }

    pub(crate) fn matches_prediction(&self, unstaged: &Editor) -> bool {
        matches!(self.staged, StagedComparison::Optimistic(sequence)
            if unstaged.optimistic_index().is_some_and(|index| index.sequence == sequence))
            && self
                .editor
                .published
                .combined
                .as_ref()
                .is_some_and(|combined| {
                    Rc::ptr_eq(&combined.unstaged.changes, &unstaged.published.changes)
                })
    }

    pub(crate) fn update(
        take_previous: impl FnOnce() -> Option<Self>,
        staged: Option<&Editor>,
        unstaged: &Editor,
        documents: &Documents,
        folds_open: bool,
    ) -> Option<Self> {
        let source = match &unstaged.source {
            Source::Worktree(identity) => Source::Worktree(identity.clone()),
            Source::WorktreeDeletion(identity) => Source::WorktreeDeletion(identity.clone()),
            Source::Staged { .. } => return None,
        };
        let document = documents.text(unstaged.pane.buffer_id)?;
        let mut comparison = unstaged.head_comparison.borrow_mut();
        enum IndexSource<'a> {
            Predicted(&'a OptimisticIndex),
            Published(&'a Editor, &'a TextBuffer),
        }
        let index = if let Some((index, previous_lines)) = &unstaged.optimistic {
            let head = index.head.as_ref().unwrap_or(&index.baseline);
            if comparison
                .as_ref()
                .is_none_or(|(previous, _)| previous != head)
            {
                // On the first stage, the previous Index already was HEAD.
                // Reuse that comparison so the hunk stays visible during prediction.
                let lines = if head == &index.baseline {
                    previous_lines.clone()
                } else {
                    ComparisonLines::default()
                };
                *comparison = Some((head.clone(), lines));
            }
            IndexSource::Predicted(index)
        } else {
            let staged = staged?;
            if !staged.shares_index(unstaged) {
                return None;
            }
            staged.prepare_head_comparison(unstaged, &mut comparison);
            IndexSource::Published(staged, documents.text(staged.pane.buffer_id)?)
        };
        let (baseline, lines) = comparison.as_ref()?;
        let head = baseline.clone();
        lines.poll(document, move || (*head).clone());
        let changes = Rc::clone(&*lines.completed(document.version())?);
        let baseline = baseline.as_str();
        // The worktree may see a newer Index before the staged comparison arrives.
        // Keep the displayed editor and its cursor until both sources agree.
        let mut editor = if let Some(previous) = take_previous() {
            let mut editor = previous.editor;
            if matches!(source, Source::WorktreeDeletion(_)) {
                editor.focus = DiffFocus::Baseline;
            }
            editor.source = source;
            if editor.published.index.rope() != baseline {
                editor.published.index.replace_readonly(baseline).ok()?;
            }
            editor
        } else {
            Editor::new_comparison(unstaged.pane, unstaged.target.clone(), source, baseline)
        };
        let anchor = editor.fold_anchor(documents);
        editor.pane = unstaged.pane;
        editor
            .published
            .publish(document, editor.pane.view_id, changes);
        let (staged, rows) = match index {
            IndexSource::Published(source, current) => (
                StagedComparison::Published {
                    shared_rows: source.shares_patch_rows(unstaged, current),
                },
                source.published.comparison_rows(current),
            ),
            IndexSource::Predicted(index) => (
                StagedComparison::Optimistic(index.sequence),
                selection::ComparisonRows::new(
                    AlignedChange::project(index.staged.changes.clone()).into(),
                    &editor.published.index,
                    &unstaged.published.index,
                ),
            ),
        };
        editor.published.combined = Some(project_hunks::CombinedChanges::new(
            &editor.published.changes,
            rows,
            unstaged.published.comparison_rows(document),
        ));
        editor.sync_section_fold_default(folds_open);
        editor.rebuild_section(documents, true, anchor);
        Some(Self { editor, staged })
    }
}

impl Editor {
    fn prepare_head_comparison(
        &self,
        unstaged: &Self,
        comparison: &mut Option<(Arc<String>, ComparisonLines)>,
    ) {
        if let Some(head) = &unstaged.filtered_head {
            if comparison
                .as_ref()
                .is_none_or(|(previous, _)| **previous != head.text)
            {
                *comparison = Some((Arc::new(head.text.clone()), ComparisonLines::default()));
            }
        } else {
            let baseline = if matches!(&self.source, Source::Staged { original_oid, staged_oid, .. } if original_oid == staged_oid)
            {
                &unstaged.published.index
            } else {
                &self.published.index
            };
            if comparison
                .as_ref()
                .is_none_or(|(previous, _)| baseline.rope() != previous.as_str())
            {
                *comparison = Some((Arc::new(baseline.text()), ComparisonLines::default()));
            }
        }
    }

    fn shares_patch_rows(&self, unstaged: &Self, raw: &TextBuffer) -> bool {
        let index = &unstaged.published.index;
        let head = &self.published.index;
        let unchanged_head = unstaged.filtered_head.as_ref().is_none_or(|filtered| {
            head.line_count() == filtered.text.matches('\n').count() + 1
                && head.text().lines().eq(filtered.text.lines())
        });
        unchanged_head
            && (raw.rope() == index.rope()
                || raw.line_count() == index.line_count()
                    && raw.text().lines().eq(index.text().lines()))
    }

    pub(super) fn shares_index(&self, unstaged: &Self) -> bool {
        let Source::Staged {
            original_oid,
            staged_oid,
            ..
        } = &self.source
        else {
            return false;
        };
        let (Source::Worktree(index) | Source::WorktreeDeletion(index)) = &unstaged.source else {
            return false;
        };
        index.blob_oid().unwrap_or_default() == staged_oid.as_str()
            && unstaged
                .filtered_head
                .as_ref()
                .is_none_or(|head| &head.oid == original_oid)
    }

    fn fold_anchor(&self, documents: &Documents) -> SectionSource {
        if self.comparison_matches_document(documents) {
            SectionSource::Current
        } else {
            SectionSource::Baseline
        }
    }

    fn rebuild_section(&mut self, documents: &Documents, combined: bool, anchor: SectionSource) {
        let document = documents
            .text(self.pane.buffer_id)
            .expect("a published comparison has a document");
        self.published.section_diff = self
            .published
            .changes
            .iter()
            .any(|change| section_diff::is_replacement(&change.lines))
            .then(|| {
                Rc::new(section_diff::SectionDiff::new(
                    &self.published.index,
                    document,
                    &self.published.changes,
                    combined,
                ))
            });
        self.section_folds.rebuild(
            &self.published,
            document,
            anchor,
            self.visible_edit_cursors(documents, document).as_ref(),
        );
        self.keep_section_cursor_on_fold(documents);
    }

    fn visible_edit_cursors(
        &self,
        documents: &Documents,
        document: &TextBuffer,
    ) -> Option<EditCursors> {
        let (source, text, view) = if self.focus.is_baseline() {
            (
                SectionSource::Baseline,
                &self.published.index,
                BASELINE_VIEW,
            )
        } else {
            documents.mode(self.pane.buffer_id, self.pane.view_id)?;
            (SectionSource::Current, document, self.pane.view_id)
        };
        let edited = self
            .section_folds
            .visible_cursor_version
            .is_some_and(|version| version != document.version());
        if !edited
            && text.view(view).text_mode() == zess_text::TextMode::Normal
            && !has_explicit_selection(text, view)
        {
            return None;
        }
        let view = text.view(view);
        let slice = text.rope().slice(..);
        let inserting = view.text_mode() == zess_text::TextMode::Insert;
        let lines = view
            .selection()
            .iter()
            .map(|range| {
                let cursor = if inserting {
                    range.head
                } else {
                    range.cursor(slice)
                };
                slice.char_to_line(cursor)
            })
            .collect();
        Some(EditCursors { source, lines })
    }

    pub(crate) fn poll_section(&mut self, documents: &Documents) -> bool {
        let previous = self.published.changes.clone();
        let anchor = self.fold_anchor(documents);
        let changed = self.poll_comparison(documents);
        if !Rc::ptr_eq(&previous, &self.published.changes) {
            self.rebuild_section(documents, false, anchor);
        }
        changed
    }

    pub(crate) fn poll_section_syntax(&mut self) -> bool {
        self.published.index.poll_syntax()
    }

    pub(crate) fn map_section_line(
        &self,
        source: SectionSource,
        line: usize,
        documents: &Documents,
    ) -> usize {
        if !self.section_layout_ready(documents) {
            return line;
        }
        let target = match source {
            SectionSource::Baseline => documents
                .text(self.pane.buffer_id)
                .expect("a ready comparison has a current document"),
            SectionSource::Current => &self.published.index,
        };
        self.split_target(source, line).cursor_line(target)
    }

    pub(crate) fn baseline_text(&self) -> String {
        self.published.index.text()
    }

    pub(super) fn comparison_matches_document(&self, documents: &Documents) -> bool {
        documents
            .text(self.pane.buffer_id)
            .is_some_and(|document| self.published.matches(document))
    }

    pub(crate) fn section_layout_ready(&self, documents: &Documents) -> bool {
        self.pending_baseline.is_none() && self.comparison_matches_document(documents)
    }

    pub(crate) fn section_geometry_available(&self, documents: &Documents) -> bool {
        self.has_comparison() && !self.awaiting_geometry(documents)
    }

    fn section_changes(&self, layout: Layout) -> &[AlignedChange] {
        if self.has_comparison() {
            self.projected_changes(layout)
        } else {
            &[]
        }
    }

    fn wrapping(&self, layout: Layout) -> Option<&wrap::Wrapping> {
        self.section_folds
            .wrapping
            .as_deref()
            .filter(|wrap| wrap.layout() == layout)
    }

    pub(crate) fn scroll_section_columns(
        &mut self,
        documents: &mut Documents,
        layout: Layout,
        delta: isize,
    ) -> bool {
        if self.wrapping(layout).is_some() {
            return false;
        }
        let DisplaySources { index, current, .. } =
            self.published.display_sources(self.pane, documents);
        let old_moved = index.scroll_projected_columns(BASELINE_VIEW, delta);
        let current_moved =
            current.is_some_and(|text| text.scroll_projected_columns(self.pane.view_id, delta));
        old_moved || current_moved
    }

    pub(crate) fn section_len(&self, documents: &Documents, layout: Layout) -> usize {
        self.section_logical_len(documents, layout)
            + self
                .wrapping(layout)
                .map_or(0, wrap::Wrapping::height_delta)
    }

    fn section_logical_len(&self, documents: &Documents, layout: Layout) -> usize {
        if layout == Layout::Unified && self.is_worktree_deleted() {
            return self.published.index.line_count();
        }
        let current = self
            .displayed_text(documents)
            .map_or(1, TextBuffer::line_count);
        let offset = self.section_changes(layout).last().map_or(0, |change| {
            let end = match layout {
                Layout::Split => change.split.end,
                Layout::Unified => change.display.end,
            };
            end - change.lines.modified.end
        });
        let hidden = if self.has_comparison() {
            self.section_folds.hidden_rows()
        } else {
            0
        };
        current + offset - hidden
    }

    pub(crate) fn section_position(&self, documents: &Documents) -> SectionPosition {
        self.position_with_fold_anchor(documents, SectionSource::Baseline)
    }

    fn position_with_fold_anchor(
        &self,
        documents: &Documents,
        anchor: SectionSource,
    ) -> SectionPosition {
        let folds = &self.section_folds;
        SectionPosition {
            baseline: self.published.index.view(BASELINE_VIEW).workspace_state(),
            focus: self.focus,
            current: if matches!(self.source, Source::Staged { .. }) {
                documents.view_state(self.pane.buffer_id, self.pane.view_id)
            } else {
                None
            },
            fold_overrides: folds.overrides(anchor),
            cursor_on_closed_fold: match folds.cursor {
                FoldCursor::Marker(baseline, line) => Some((baseline, line)),
                FoldCursor::Visible | FoldCursor::Revealed(_) => None,
            },
        }
    }

    pub(crate) fn restore_section_from(&mut self, previous: &Self, documents: &mut Documents) {
        let anchor = if previous.pane == self.pane {
            previous.fold_anchor(documents)
        } else {
            SectionSource::Baseline
        };
        let position = previous.position_with_fold_anchor(documents, anchor);
        self.restore_section_view(position, documents, anchor);
        self.restore_section_cursor(previous, documents);
        self.keep_section_cursor_on_fold(documents);
    }

    fn restore_section_cursor(&mut self, previous: &Self, documents: &mut Documents) {
        if let Ok((source, line)) = previous.cursor_source_line(documents)
            && let Some(text) = previous.section_source(documents, source)
        {
            let view = if source == SectionSource::Baseline {
                BASELINE_VIEW
            } else {
                previous.pane.view_id
            };
            let target = if self.is_worktree_deleted() {
                SectionSource::Baseline
            } else {
                source
            };
            if source == SectionSource::Current && target == source && self.pane == previous.pane {
                return;
            }
            if has_explicit_selection(text, view) {
                let selection = SnapshotSelection::capture(text, view);
                self.move_section_cursor(documents, target, |text, view| {
                    selection.restore(text, view);
                });
                return;
            }
            let column = text.vertical_column(view);
            let lines = self
                .section_source(documents, target)
                .expect("the replacement section has loaded")
                .line_count();
            let line = line.min(lines.saturating_sub(1));
            self.goto_vertical_point(documents, target, line, column);
        }
    }

    pub(crate) fn restore_section_position(
        &mut self,
        position: SectionPosition,
        documents: &mut Documents,
    ) {
        self.restore_section_view(position, documents, SectionSource::Baseline);
        self.keep_section_cursor_on_fold(documents);
    }

    fn restore_section_view(
        &mut self,
        mut position: SectionPosition,
        documents: &mut Documents,
        anchor: SectionSource,
    ) {
        let state = &mut position.baseline;
        let length = self.published.index.rope().len_chars();
        for range in &mut state.ranges {
            range.anchor = range.anchor.min(length);
            range.head = range.head.min(length);
        }
        self.published
            .index
            .restore_view(
                BASELINE_VIEW,
                &state.ranges,
                state.primary,
                &state.mode,
                state.scroll,
                state.horizontal_scroll,
            )
            .expect("the saved baseline ranges fit the current comparison");
        self.focus = if self.is_worktree_deleted() {
            DiffFocus::Baseline
        } else {
            position.focus
        };
        if let Some(current) = position.current
            && matches!(self.source, Source::Staged { .. })
        {
            documents
                .restore_deferred_view(self.pane.buffer_id, self.pane.view_id, current)
                .expect("the staged document has loaded");
        }
        self.section_folds
            .restore_overrides(anchor, &position.fold_overrides);
    }

    fn section_source_cursor(&self, documents: &Documents) -> usize {
        self.cursor_source_line(documents)
            .map_or(0, |(_, line)| line)
    }

    pub(super) fn source_row(&self, layout: Layout, line: usize, baseline: bool) -> usize {
        section_source_row(self.section_changes(layout), layout, line, baseline)
    }

    fn section_cursor_raw(&self, documents: &Documents, layout: Layout) -> usize {
        self.source_row(
            layout,
            self.section_source_cursor(documents),
            self.focus.is_baseline(),
        )
    }

    pub(crate) fn section_display_row(&self, layout: Layout, raw: usize) -> usize {
        let line = if self.has_comparison() {
            self.section_folds.display_row(layout, raw)
        } else {
            raw
        };
        self.wrapping(layout)
            .map_or(line, |wrap| wrap.screen_row(line))
    }

    pub(crate) fn section_hunk_rows(
        &self,
        documents: &Documents,
        layout: Layout,
    ) -> Option<Range<usize>> {
        let (source, line) = self.cursor_source_line(documents).ok()?;
        let index = section_hunk_index(&self.published.changes, source, line)?;
        let hunk = &self.published.changes[index].lines;
        let (lines, other) = source.comparison_ranges(hunk);

        // Alignment can split a Git hunk into several edits. Project both
        // sources so leading deletions and trailing padding count as well.
        let project = |lines: &Range<usize>, baseline| {
            let first = self.source_row(layout, lines.start, baseline);
            let last = self.source_row(layout, lines.end - 1, baseline);
            first..last + 1
        };
        let baseline = source == SectionSource::Baseline;
        let mut rows = project(lines, baseline);
        if !other.is_empty() {
            let other = project(other, !baseline);
            rows.start = rows.start.min(other.start);
            rows.end = rows.end.max(other.end);
        }

        let start = self.section_display_row(layout, rows.start);
        let end = self.section_display_row(layout, rows.end);
        Some(start..end)
    }

    pub(crate) fn cursor_continuation(&self, documents: &Documents, layout: Layout) -> usize {
        let Some(wrap) = self.wrapping(layout) else {
            return 0;
        };
        let row = self.section_display_row(layout, self.section_cursor_raw(documents, layout));
        if !self.focus.is_baseline()
            && let Some(text) = self.retained_text(documents)
        {
            let pos = text
                .view(self.pane.view_id)
                .selection()
                .primary()
                .cursor(text.rope().slice(..));
            return wrap.cursor_offset(row, SectionSource::Current, pos);
        }
        self.section_point(documents)
            .map_or(0, |(source, position)| {
                wrap.cursor_offset(row, source, position)
            })
    }

    pub(crate) fn section_cursor(&self, documents: &Documents, layout: Layout) -> usize {
        self.section_display_row(layout, self.section_cursor_raw(documents, layout))
            + self.cursor_continuation(documents, layout)
    }

    fn section_raw_row(&self, layout: Layout, row: usize) -> Result<usize, usize> {
        let row = self.wrapping(layout).map_or(row, |wrap| wrap.line(row));
        if self.has_comparison() {
            self.section_folds.raw_row(layout, row)
        } else {
            Ok(row)
        }
    }

    pub(crate) fn section_unfolded_row(&self, layout: Layout, row: usize) -> usize {
        self.section_raw_row(layout, row)
            .unwrap_or_else(|index| self.section_folds.folds[index].start(layout))
    }

    pub(crate) fn section_top_line(
        &self,
        documents: &Documents,
        layout: Layout,
        row: usize,
    ) -> Option<SourcePosition> {
        let raw = self.section_unfolded_row(layout, row);
        let mut entry = SectionRow::at(self.section_changes(layout), raw, layout);
        let wrapping = self.wrapping(layout);
        if let Some(wrap) = wrapping {
            wrap.project(row, &mut entry);
        }
        let (source, text, line) = if let Some(line) = entry
            .original
            .filter(|&line| line < self.published.index.line_count())
        {
            (SectionSource::Baseline, &self.published.index, line)
        } else {
            let text = self.displayed_text(documents)?;
            (
                SectionSource::Current,
                text,
                entry.current.filter(|&line| line < text.line_count())?,
            )
        };
        let offset = wrapping
            .and_then(|wrap| wrap.continuation_start(row, source))
            .map_or(0, |start| start - text.line_to_char(line));
        Some(SourcePosition {
            source,
            line,
            offset,
        })
    }

    pub(crate) fn section_top_row(
        &self,
        documents: &Documents,
        layout: Layout,
        point: SourcePosition,
    ) -> usize {
        let text = match point.source {
            SectionSource::Baseline => &self.published.index,
            SectionSource::Current => {
                let Some(text) = self.displayed_text(documents) else {
                    return 0;
                };
                text
            }
        };
        let line = point.line.min(text.line_count().saturating_sub(1));
        let raw = section_source_row(
            self.section_changes(layout),
            layout,
            line,
            point.source == SectionSource::Baseline,
        );
        let row = self.section_display_row(layout, raw);
        self.wrapping(layout).map_or(row, |wrap| {
            row + wrap.cursor_offset(row, point.source, text.line_to_char(line) + point.offset)
        })
    }

    pub(crate) fn expand_section_row(&mut self, layout: Layout, row: usize) -> bool {
        let Err(index) = self.section_raw_row(layout, row) else {
            return false;
        };
        self.section_folds.set_open(index, true);
        true
    }

    pub(crate) fn set_section_folds_open(&mut self, open: bool) {
        self.section_folds.set_all_open(open);
    }

    pub(crate) fn sync_section_fold_default(&mut self, open: bool) {
        if self.section_folds.default_open != open {
            self.set_section_folds_open(open);
        }
    }

    pub(crate) fn cursor_on_fold_marker(&self, documents: &Documents) -> bool {
        matches!(self.section_folds.cursor, FoldCursor::Marker(baseline, line)
            if self.focus.is_baseline() == baseline && self.section_source_cursor(documents) == line)
    }

    pub(crate) fn keep_section_cursor_on_fold(&mut self, documents: &Documents) {
        self.section_folds.clear_reveal();
        let baseline = self.focus.is_baseline();
        let line = self.section_source_cursor(documents);
        self.section_folds.cursor = if let Some(index) =
            self.section_folds.cursor_fold(baseline, line)
            && !self.section_folds.folds[index].open
        {
            FoldCursor::Marker(baseline, line)
        } else {
            FoldCursor::Visible
        };
    }

    pub(crate) fn reveal_section_cursor(&mut self, documents: &Documents) {
        let index = self.section_folds.cursor_fold(
            self.focus.is_baseline(),
            self.section_source_cursor(documents),
        );
        self.section_folds.reveal(index);
    }

    pub(crate) fn sync_section_cursor(&mut self, documents: &Documents, active: bool) {
        if !active {
            if matches!(self.section_folds.cursor, FoldCursor::Revealed(_)) {
                self.keep_section_cursor_on_fold(documents);
            }
            return;
        }
        if self.cursor_on_fold_marker(documents) {
            if self.section_layout_ready(documents)
                && let Some(document) = documents.text(self.pane.buffer_id)
                && let Some(edit) = self.visible_edit_cursors(documents, document)
            {
                self.section_folds.rebuild(
                    &self.published,
                    document,
                    SectionSource::Current,
                    Some(&edit),
                );
            }
            return;
        }
        self.reveal_section_cursor(documents);
    }

    fn split_motion_changes(&self) -> &[AlignedChange] {
        self.published
            .section_diff
            .as_ref()
            .map_or(&self.published.changes, |diff| &diff.split_deletions)
    }

    fn is_split_deletion(&self, line: usize) -> bool {
        let changes = self.split_motion_changes();
        let next = changes.partition_point(|change| change.lines.original.end <= line);
        changes
            .get(next)
            .is_some_and(|change| change.lines.original.contains(&line))
    }

    pub(crate) fn follows_current(&self) -> bool {
        match self.focus {
            DiffFocus::Current => true,
            DiffFocus::Baseline => false,
            DiffFocus::SplitDeletion => {
                self.is_split_deletion(self.published.index.view(BASELINE_VIEW).cursor().0)
            }
        }
    }

    pub(crate) fn split_side(&self, layout: Layout) -> Option<SectionSource> {
        (layout == Layout::Split).then(|| {
            if self.follows_current() {
                SectionSource::Current
            } else {
                SectionSource::Baseline
            }
        })
    }

    pub(crate) const fn follow_split_deletion(&mut self) {
        if self.focus.is_baseline() && !self.is_worktree_deleted() {
            self.focus = DiffFocus::SplitDeletion;
        }
    }

    fn motion_changes(&self, documents: &Documents, layout: Layout) -> &[AlignedChange] {
        if layout == Layout::Split && self.section_geometry_available(documents) {
            return self.split_motion_changes();
        }
        self.section_changes(layout)
    }

    pub(crate) fn section_line(
        &self,
        documents: &Documents,
        layout: Layout,
        row: usize,
    ) -> (SectionSource, usize) {
        let raw = self.section_target_row(documents, layout, row);
        if self.is_worktree_deleted() {
            return (
                SectionSource::Baseline,
                raw.min(self.published.index.line_count() - 1),
            );
        }
        let changes = self.section_changes(layout);
        let entry = SectionRow::at(changes, raw, layout);
        if let Some(line) = entry.current {
            return (SectionSource::Current, line);
        }
        let original = entry.original.expect("a removed row has a baseline line");
        if layout == Layout::Split && !self.is_split_deletion(original) {
            let next = changes.partition_point(|change| change.split.end <= raw);
            let last = documents
                .line_count(self.pane.buffer_id)
                .expect("the comparison has a current document")
                - 1;
            return (
                SectionSource::Current,
                changes[next].lines.modified.end.min(last),
            );
        }
        (SectionSource::Baseline, original)
    }

    pub(crate) fn move_across_folds(
        &mut self,
        documents: &mut Documents,
        down: bool,
    ) -> Result<bool> {
        if self.section_folds.hidden_rows() == 0 || !self.section_geometry_available(documents) {
            return Ok(false);
        }
        let command = if down {
            zess_text::TextCommand::MoveDown
        } else {
            zess_text::TextCommand::MoveUp
        };
        let baseline = self.focus.is_baseline();
        let folds = &self.section_folds;
        if baseline {
            if !matches!(
                self.published.index.view(BASELINE_VIEW).mode(),
                "normal" | "select"
            ) {
                return Ok(false);
            }
            let lines = self.published.index.line_count();
            self.published.index.execute_with_vertical_distance(
                BASELINE_VIEW,
                command,
                &|row, count| folds.source_distance(baseline, row, count, lines, down),
            )?;
        } else {
            let pane = self.pane;
            if !matches!(
                documents.mode(pane.buffer_id, pane.view_id),
                Some("normal" | "select")
            ) {
                return Ok(false);
            }
            let lines = documents
                .line_count(pane.buffer_id)
                .expect("the comparison has a document");
            documents.edit(pane.buffer_id, pane.view_id, |text| {
                text.execute_with_vertical_distance(pane.view_id, command, &|row, count| {
                    folds.source_distance(baseline, row, count, lines, down)
                })
            })?;
        }
        Ok(true)
    }

    fn section_target_row(&self, documents: &Documents, layout: Layout, row: usize) -> usize {
        let row = row.min(self.section_len(documents, layout).saturating_sub(1));
        self.section_raw_row(layout, row).unwrap_or_else(|index| {
            let fold = &self.section_folds.folds[index];
            if row + 1 < self.section_len(documents, layout) {
                fold.start(layout) + fold.original.len()
            } else {
                fold.start(layout).saturating_sub(1)
            }
        })
    }

    pub(crate) fn goto_section_row(
        &mut self,
        documents: &mut Documents,
        layout: Layout,
        row: usize,
        baseline: bool,
    ) {
        let row = self.section_target_row(documents, layout, row);
        self.goto_section_raw_row(documents, layout, row, baseline);
    }

    fn goto_section_raw_row(
        &mut self,
        documents: &mut Documents,
        layout: Layout,
        row: usize,
        baseline: bool,
    ) {
        let baseline = baseline || self.is_worktree_deleted();
        let changes = self.section_changes(layout);
        let entry = SectionRow::at(changes, row, layout);
        let deletion = !baseline
            && layout == Layout::Split
            && entry.current.is_none()
            && entry
                .original
                .is_some_and(|line| self.is_split_deletion(line));
        let baseline = baseline || deletion;
        let line = if baseline {
            entry.original
        } else {
            entry.current
        }
        .unwrap_or_else(|| {
            // An aligned row can belong solely to the other source.
            let next = changes.partition_point(|change| match layout {
                Layout::Split => change.split.end <= row,
                Layout::Unified => change.display.end <= row,
            });
            let change = &changes[next];
            if baseline {
                change.lines.original.end
            } else if layout == Layout::Split {
                change.lines.modified.end
            } else {
                change.lines.modified.start
            }
        });
        if baseline {
            if !self.focus.is_baseline()
                || self.published.index.view(BASELINE_VIEW).cursor().0 != line
            {
                self.published.index.goto_line(BASELINE_VIEW, line);
            }
            self.focus = if deletion {
                DiffFocus::SplitDeletion
            } else {
                DiffFocus::Baseline
            };
            return;
        }
        let pane = self.pane;
        if self.focus.is_baseline() {
            self.published.index.cancel_pending_command(BASELINE_VIEW);
            self.focus = DiffFocus::Current;
        } else if documents
            .position(pane.buffer_id, pane.view_id)
            .is_some_and(|(row, _)| row == line)
        {
            return;
        }
        let _ = documents.edit(pane.buffer_id, pane.view_id, |text| {
            text.goto_line(pane.view_id, line);
            Ok(TextEffect::default())
        });
    }

    pub(crate) fn section_fold_command(
        &mut self,
        documents: &mut Documents,
        layout: Layout,
        command: ProjectDiffFoldCommand,
    ) {
        use ProjectDiffFoldCommand::*;

        let count = self.take_hunk_count(documents);
        if !self.section_geometry_available(documents) {
            return;
        }
        let raw = self.section_cursor_raw(documents, layout);
        let folds = &self.section_folds.folds;
        match command {
            Next | Previous => {
                let target = if matches!(command, Next) {
                    let next = folds.partition_point(|fold| fold.start(layout) <= raw);
                    folds.get(next.saturating_add(count - 1))
                } else {
                    let previous = folds
                        .partition_point(|fold| fold.start(layout) + fold.original.len() - 1 < raw);
                    previous
                        .checked_sub(count)
                        .and_then(|index| folds.get(index))
                };
                if let Some(fold) = target {
                    let row = if matches!(command, Previous) {
                        fold.start(layout) + fold.original.len() - 1
                    } else {
                        fold.start(layout)
                    };
                    let baseline = layout == Layout::Split && !self.follows_current();
                    self.goto_section_raw_row(documents, layout, row, baseline);
                    self.keep_section_cursor_on_fold(documents);
                }
            }
            Toggle | Open | Close => {
                let end = folds.partition_point(|fold| fold.start(layout) <= raw);
                if let Some(index) = end.checked_sub(1) {
                    let fold = &folds[index];
                    if raw - fold.start(layout) < fold.original.len() {
                        let open =
                            matches!(command, Open) || (matches!(command, Toggle) && !fold.open);
                        self.section_folds.set_open(index, open);
                        self.keep_section_cursor_on_fold(documents);
                    }
                }
            }
            OpenAll | CloseAll => unreachable!("all folds are changed by Project Diff"),
        }
    }

    pub(crate) fn goto_section_source_line(
        &mut self,
        documents: &mut Documents,
        layout: Layout,
        source: SectionSource,
        line: usize,
    ) {
        let baseline = source == SectionSource::Baseline;
        let row = section_source_row(self.section_changes(layout), layout, line, baseline);
        self.goto_section_raw_row(documents, layout, row, baseline);
        self.reveal_section_cursor(documents);
    }

    pub(crate) fn section_source<'a>(
        &'a self,
        documents: &'a Documents,
        source: SectionSource,
    ) -> Option<&'a TextBuffer> {
        match source {
            SectionSource::Baseline => Some(&self.published.index),
            SectionSource::Current if self.is_worktree_deleted() => None,
            SectionSource::Current => documents.text(self.pane.buffer_id),
        }
    }

    pub(crate) fn visible_characters<'a>(
        &'a self,
        text: &'a TextBuffer,
        source: SectionSource,
        range: Range<usize>,
    ) -> impl Iterator<Item = Range<usize>> + 'a {
        let mut start = range.start;
        self.section_folds
            .folds
            .iter()
            .filter(|fold| !fold.open)
            .map(move |fold| fold.source_lines(source == SectionSource::Baseline))
            .map(|lines| text.line_to_char(lines.start)..text.line_to_char(lines.end))
            .chain(std::iter::once(range.end..range.end))
            .filter_map(move |hidden| {
                let visible = start..hidden.start.min(range.end);
                start = start.max(hidden.end);
                (!visible.is_empty()).then_some(visible)
            })
    }

    /// Adjacent source lines in display order. Closed folds and file headers
    /// separate runs, so a motion or regular expression cannot read across them.
    pub(crate) fn visible_runs(
        &self,
        documents: &Documents,
        layout: Layout,
        side: Option<SectionSource>,
        from_marker: Option<zess_ui::ScrollDirection>,
    ) -> Vec<(SectionSource, Range<usize>)> {
        let mut runs = Vec::new();
        let source = if self.is_worktree_deleted() || side == Some(SectionSource::Baseline) {
            SectionSource::Baseline
        } else {
            SectionSource::Current
        };
        let Some(text) = self.section_source(documents, source) else {
            return runs;
        };
        let mut first = 0;
        let mut changes = self.motion_changes(documents, layout).iter().peekable();
        let mut push = |lines: Range<usize>| {
            let mut cursor = lines.start;
            if source == SectionSource::Current {
                while let Some(change) = changes.next_if(|change| {
                    change.lines.modified.start < lines.end || lines.end == text.line_count()
                }) {
                    let old = change.lines.original.clone();
                    if old.is_empty() {
                        continue;
                    }
                    let insertion = change.lines.modified.start.min(lines.end);
                    if cursor < insertion {
                        runs.push((source, cursor..insertion));
                    }
                    runs.push((SectionSource::Baseline, old));
                    cursor = insertion;
                }
            }
            if cursor < lines.end {
                runs.push((source, cursor..lines.end));
            }
        };
        for fold in self.section_folds.folds.iter().filter(|fold| !fold.open) {
            let hidden = fold.source_lines(source == SectionSource::Baseline);
            push(first..hidden.start);
            first = hidden.end;
        }
        push(first..text.line_count());
        if let Some(direction) = from_marker
            && let Some(index) = self.section_folds.cursor_fold(
                self.focus.is_baseline(),
                self.section_source_cursor(documents),
            )
        {
            let fold = &self.section_folds.folds[index];
            runs.retain(|(source, lines)| {
                let hidden = fold.source_lines(*source == SectionSource::Baseline);
                match direction {
                    zess_ui::ScrollDirection::Up => lines.end <= hidden.start,
                    zess_ui::ScrollDirection::Down => lines.start >= hidden.end,
                }
            });
        }
        runs
    }

    fn section_numbers(
        &self,
        documents: &Documents,
        viewport: SectionViewport,
        selection: Option<&SectionSelection>,
    ) -> SectionNumbers {
        let mut result = SectionNumbers::default();
        let LineNumbers::Relative(line) = viewport.line_numbers else {
            return result;
        };
        let layout = viewport.layout;
        let side = match selection {
            Some(SectionSelection::Source { source, .. }) => Some(*source),
            Some(SectionSelection::Unified { layout, .. }) => {
                (*layout == Layout::Split).then_some(SectionSource::Current)
            }
            None => self.split_side(layout),
        };
        let mut first = 0;
        for (side, lines) in self.visible_runs(documents, layout, side, None) {
            let positions = match side {
                SectionSource::Baseline => &mut result.original,
                SectionSource::Current => &mut result.current,
            };
            let count = lines.len();
            positions.push(lines, first);
            first += count;
        }
        result.numbering = if self.focus.is_baseline() {
            result.original.anchored_at(line)
        } else {
            result.current.anchored_at(line)
        };
        result
    }

    pub(crate) fn selection_crosses_gap(
        &self,
        documents: &Documents,
        layout: Layout,
        source: SectionSource,
        first: usize,
        second: usize,
    ) -> bool {
        if !self.section_geometry_available(documents) {
            return false;
        }
        let text = self
            .section_source(documents, source)
            .expect("the selection belongs to a loaded source");
        let start = text.rope().char_to_line(first.min(second));
        let end = text.rope().char_to_line(first.max(second));
        let baseline = source == SectionSource::Baseline;
        let next = self
            .section_folds
            .folds
            .partition_point(|fold| fold.source_lines(baseline).end <= start);
        if self.section_folds.folds[next..]
            .iter()
            .take_while(|fold| fold.source_lines(baseline).start <= end)
            .any(|fold| !fold.open)
        {
            return true;
        }
        if layout == Layout::Split && baseline {
            return false;
        }
        if source == SectionSource::Baseline {
            return self
                .unified_boundary(documents, layout, source, first, false)
                .0
                != self
                    .unified_boundary(documents, layout, source, second, false)
                    .0;
        }
        let changes = self.motion_changes(documents, layout);
        let next = changes.partition_point(|change| change.lines.modified.start <= start);
        changes[next..]
            .iter()
            .take_while(|change| change.lines.modified.start <= end)
            .any(|change| !change.lines.original.is_empty())
    }

    // A deletion occupies an interval in the original and a single insertion
    // point in the current document. Both offsets advance in display order.
    pub(crate) fn unified_boundary(
        &self,
        documents: &Documents,
        layout: Layout,
        source: SectionSource,
        offset: usize,
        inclusive: bool,
    ) -> (usize, usize) {
        let text = self
            .section_source(documents, source)
            .expect("the selected source is loaded");
        let line = text.rope().char_to_line(offset);
        let edge = if inclusive {
            text.grapheme_end(offset)
        } else {
            offset
        };
        let changes = self.motion_changes(documents, layout);
        match source {
            SectionSource::Current => {
                let next = changes.partition_point(|change| change.lines.modified.start <= line);
                let old = next.checked_sub(1).map_or(0, |i| {
                    self.published
                        .index
                        .line_to_char(changes[i].lines.original.end)
                });
                (edge, old)
            }
            SectionSource::Baseline => {
                let next = changes.partition_point(|change| change.lines.original.end <= line);
                let current = documents
                    .text(self.pane.buffer_id)
                    .expect("the selected comparison has a document");
                if let Some(change) = changes.get(next)
                    && change.lines.original.contains(&line)
                {
                    (current.line_to_char(change.lines.modified.start), edge)
                } else {
                    let position = match self.split_target(source, line) {
                        SplitTarget::Insertion(at) => current.line_to_char(at),
                        SplitTarget::Line(row) if row >= current.line_count() => {
                            current.rope().len_chars()
                        }
                        SplitTarget::Line(row) => {
                            let column = edge - text.line_to_char(line);
                            let end = current.line_to_char(row + 1);
                            (current.line_to_char(row) + column).min(end)
                        }
                    };
                    (position, edge)
                }
            }
        }
    }

    pub(crate) fn unified_deletions<'a>(
        &'a self,
        documents: &'a Documents,
        layout: Layout,
        original: Range<usize>,
    ) -> impl Iterator<Item = (usize, Range<usize>)> + 'a {
        let current = documents
            .text(self.pane.buffer_id)
            .expect("the selected comparison has a document");
        let changes = self.motion_changes(documents, layout);
        let start = changes.partition_point(|change| {
            self.published.index.line_to_char(change.lines.original.end) <= original.start
        });
        changes[start..]
            .iter()
            .take_while(move |change| {
                self.published
                    .index
                    .line_to_char(change.lines.original.start)
                    < original.end
            })
            .filter_map(move |change| {
                let lines = &change.lines;
                let start = self
                    .published
                    .index
                    .line_to_char(lines.original.start)
                    .max(original.start);
                let end = self
                    .published
                    .index
                    .line_to_char(lines.original.end)
                    .min(original.end);
                (start < end).then(|| (current.line_to_char(lines.modified.start), start..end))
            })
    }

    fn split_deletion_hit(&self, event: &MouseEvent) -> Option<usize> {
        if self.unified.is_some() || !self.worktree.contains(event) {
            return None;
        }
        let area = self.worktree.area?;
        let row = usize::from(event.row) - area.y;
        if self.worktree.positions.get(row)?.is_some() {
            return None;
        }
        let old = self.baseline_hit.positions.get(row)?.as_ref()?;
        let line = self
            .published
            .index
            .rope()
            .try_char_to_line(*old.first()?)
            .ok()?;
        if !self.is_split_deletion(line) {
            return None;
        }
        let column = usize::from(event.column).saturating_sub(area.x + self.worktree.gutter);
        old.get(column).or_else(|| old.last()).copied()
    }

    pub(crate) fn section_mouse(
        &mut self,
        event: &MouseEvent,
        scroll_lines: usize,
        documents: &mut Documents,
    ) -> Result<bool> {
        if let Some(position) = self.split_deletion_hit(event) {
            let extend = event.kind == MouseKind::Drag;
            if !extend || self.baseline_hit.dragging {
                self.focus_side(SectionSource::Baseline, documents);
                select_with_mouse(&mut self.published.index, BASELINE_VIEW, position, extend)?;
                self.baseline_hit.dragging = true;
                self.follow_split_deletion();
            }
            return Ok(true);
        }
        self.mouse(event, scroll_lines, documents)
    }

    pub(crate) fn section_hit(
        &self,
        event: &MouseEvent,
        source: Option<SectionSource>,
    ) -> Option<(SectionSource, usize)> {
        let row = usize::from(event.row);
        let column = usize::from(event.column);
        if source != Some(SectionSource::Baseline)
            && let Some(position) = self.split_deletion_hit(event)
        {
            return Some((SectionSource::Baseline, position));
        }
        let visible = if let Some(viewport) = &self.unified {
            let area = self.worktree.area?;
            if !area.contains(column, row) {
                return None;
            }
            match viewport.rows.get(row - area.y)?.as_ref()? {
                UnifiedRow::Removed(_) => SectionSource::Baseline,
                UnifiedRow::Current {
                    original: Some(_), ..
                } => source.unwrap_or(SectionSource::Current),
                UnifiedRow::Current { .. } => SectionSource::Current,
            }
        } else if let Some(source) = source {
            source
        } else if self.baseline_hit.contains(event) {
            SectionSource::Baseline
        } else if self.worktree.contains(event) {
            SectionSource::Current
        } else {
            return None;
        };
        if source.is_some_and(|source| source != visible)
            || (visible == SectionSource::Current && self.is_worktree_deleted())
        {
            return None;
        }
        let hit = match visible {
            SectionSource::Baseline => &self.baseline_hit,
            SectionSource::Current => &self.worktree,
        };
        let area = hit.area?;
        let offset = row.checked_sub(area.y + hit.header_rows)?;
        let positions = hit.positions.get(offset)?.as_ref()?;
        let text_start = area.x + hit.gutter;
        let column = if event.kind == MouseKind::Drag {
            column.saturating_sub(text_start)
        } else {
            column.checked_sub(text_start)?
        };
        let position = positions.get(column).or_else(|| positions.last())?;
        Some((visible, *position))
    }

    pub(crate) fn section_point(&self, documents: &Documents) -> Option<(SectionSource, usize)> {
        let (source, view) = if self.focus.is_baseline() {
            (SectionSource::Baseline, BASELINE_VIEW)
        } else {
            documents.position(self.pane.buffer_id, self.pane.view_id)?;
            (SectionSource::Current, self.pane.view_id)
        };
        let text = self.section_source(documents, source)?;
        let position = text
            .view(view)
            .selection()
            .primary()
            .cursor(text.rope().slice(..));
        Some((source, position))
    }

    pub(crate) fn focus_comparison_side(
        &mut self,
        side: SectionSource,
        documents: &mut Documents,
    ) -> bool {
        if let Some(diff) = &self.published.section_diff
            && self.comparison_matches_document(documents)
            && let Some((source, position)) = self.section_point(documents)
            && source != side
            && let Some(target) =
                diff.paired_position(source, self.section_source_cursor(documents), position)
        {
            self.move_section_cursor(documents, side, |text, view| {
                if !has_explicit_selection(text, view) {
                    text.select_at(view, target, false);
                }
            });
            return true;
        }
        self.focus_side(side, documents)
    }

    pub(crate) fn restore_jump(
        &mut self,
        documents: &mut Documents,
        focus: DiffFocus,
        jump: &zess_text::TrackedJump,
    ) {
        self.cancel_hunk_navigation();
        let source = if focus.is_baseline() {
            SectionSource::Baseline
        } else {
            SectionSource::Current
        };
        self.move_section_cursor(documents, source, |text, view| {
            text.restore_jump(view, jump);
        });
        self.focus = focus;
    }

    pub(crate) fn goto_section_point(
        &mut self,
        documents: &mut Documents,
        source: SectionSource,
        position: usize,
    ) {
        self.move_section_cursor(documents, source, |text, view| {
            text.select_at(view, position, false);
        });
    }

    pub(crate) fn set_section_selection(
        &mut self,
        documents: &mut Documents,
        source: SectionSource,
        anchor: usize,
        head: usize,
        mode: zess_text::TextMode,
    ) {
        self.move_section_cursor(documents, source, |text, view| {
            text.set_text_mode(view, mode)
                .expect("normal and select modes are available on both sides of a comparison");
            text.select_at(view, anchor, false);
            if head != anchor {
                text.select_at(view, head, true);
            }
        });
    }

    pub(crate) fn goto_vertical_point(
        &mut self,
        documents: &mut Documents,
        source: SectionSource,
        line: usize,
        column: u32,
    ) {
        self.move_section_cursor(documents, source, |text, view| {
            text.goto_vertical_line(view, line, column);
        });
    }

    pub(crate) fn move_section_cursor(
        &mut self,
        documents: &mut Documents,
        source: SectionSource,
        move_cursor: impl FnOnce(&mut TextBuffer, u64),
    ) {
        match source {
            SectionSource::Baseline => {
                move_cursor(&mut self.published.index, BASELINE_VIEW);
                if !self.focus.is_baseline() {
                    self.focus = DiffFocus::Baseline;
                }
            }
            SectionSource::Current => {
                let pane = self.pane;
                let _ = documents.edit(pane.buffer_id, pane.view_id, |text| {
                    move_cursor(text, pane.view_id);
                    Ok(TextEffect::default())
                });
                if self.focus.is_baseline() {
                    self.published.index.cancel_pending_command(BASELINE_VIEW);
                    self.focus = DiffFocus::Current;
                }
            }
        }
    }

    pub(crate) fn fold_gutter_contains(&self, event: &MouseEvent) -> bool {
        self.baseline_hit.area.is_some_and(|area| {
            let gutter = PreviewArea {
                width: self.baseline_hit.gutter.max(1).min(area.width),
                ..area
            };
            gutter.contains(event.column.into(), event.row.into())
        })
    }

    pub(crate) fn worktree_pane(&self) -> Option<DocumentPane> {
        matches!(self.source, Source::Worktree(_)).then_some(self.pane)
    }

    pub(crate) const fn clear_section_hit(&mut self) {
        self.section_folds.visible_cursor_version = None;
        self.worktree.area = None;
        self.baseline_hit.area = None;
    }

    #[expect(
        clippy::too_many_lines,
        reason = "The section projects one sequence of comparison rows into both panes so folds, selection overlays, gutter markers, and pointer hits use the same row mapping."
    )]
    pub(crate) fn render_section(
        &mut self,
        frame: &mut Frame,
        documents: &mut Documents,
        viewport: SectionViewport,
        section_focused: bool,
        selection: Option<&SectionSelection>,
    ) {
        let pane = self.pane;
        let Some(displayed) = self.displayed_text(documents) else {
            return;
        };
        let current_lines = displayed.line_count();
        let Columns {
            old_area,
            current_area,
            old_gutter,
            current_gutter,
        } = Columns::new(
            viewport.body,
            viewport.layout,
            self.published.index.line_count(),
            current_lines,
            self.section_logical_len(documents, viewport.layout),
        );
        let split = viewport.layout == Layout::Split;
        let stale = self.awaiting_geometry(documents);
        let comparison_ready = self.published.matches(displayed);
        let numbers = if section_focused && !stale {
            self.section_numbers(documents, viewport, selection)
        } else {
            SectionNumbers::default()
        };
        let rows = viewport.project_rows(self, current_lines);
        let unified_rows = (!split).then(|| {
            rows.iter()
                .map(|row| {
                    row.as_ref().ok().and_then(|row| {
                        row.current
                            .map(|line| UnifiedRow::Current {
                                line,
                                original: row.original,
                            })
                            .or_else(|| row.original.map(UnifiedRow::Removed))
                    })
                })
                .collect()
        });
        let projected_selection;
        let show_original_context = self.focus.is_baseline()
            && !matches!(selection, Some(SectionSelection::Unified { .. }));
        let (old_selection, current_selection) =
            if let Some(SectionSelection::Source { source, range }) = selection {
                let selected_baseline = *source == SectionSource::Baseline;
                projected_selection = if !split
                    && selected_baseline != self.focus.is_baseline()
                    && comparison_ready
                {
                    let text = self
                        .displayed_text(documents)
                        .expect("the project section has a document");
                    context_selection(*source, range, &self.published.index, text, &rows)
                } else {
                    Vec::new()
                };
                let range = std::slice::from_ref(range);
                let projected = projected_selection.as_slice();
                if selected_baseline {
                    (Some(range), Some(projected))
                } else {
                    (Some(projected), Some(range))
                }
            } else if let Some(SectionSelection::Unified {
                layout,
                original,
                current,
            }) = selection
            {
                let selected = if split || *layout == Layout::Split {
                    projected_selection = original
                        .iter()
                        .flat_map(|range| self.unified_deletions(documents, *layout, range.clone()))
                        .map(|(_, deletion)| deletion)
                        .collect();
                    projected_selection.as_slice()
                } else {
                    original.as_slice()
                };
                (Some(selected), Some(current.as_slice()))
            } else {
                (None, None)
            };
        let wrapping = self
            .section_folds
            .wrapping
            .clone()
            .filter(|wrap| wrap.layout() == viewport.layout);
        let pane_focused = section_focused && !self.focus.is_baseline();
        let DisplaySources { index, current, .. } = self.published.display_sources(pane, documents);
        let text = current.expect("the project section has a document");
        let (old, current) = if let Some(wrap) = wrapping {
            let old_rows = wrap.fragments(
                index,
                SectionSource::Baseline,
                viewport.first_display_row,
                &rows,
            );
            let new_rows = wrap.fragments(
                text,
                SectionSource::Current,
                viewport.first_display_row,
                &rows,
            );
            (
                index.render_wrapped_projected(
                    BASELINE_VIEW,
                    old_area.width - old_gutter,
                    old_rows,
                    section_focused && self.focus.is_baseline(),
                    old_selection,
                    &wrap.indicator,
                ),
                text.render_wrapped_projected(
                    pane.view_id,
                    current_area.width - current_gutter,
                    new_rows,
                    pane_focused,
                    current_selection,
                    &wrap.indicator,
                ),
            )
        } else {
            (
                render_lines(
                    index,
                    BASELINE_VIEW,
                    old_area.width - old_gutter,
                    rows.iter().filter_map(|row| row.as_ref().ok()?.original),
                    section_focused && self.focus.is_baseline(),
                    old_selection,
                ),
                render_lines(
                    text,
                    pane.view_id,
                    current_area.width - current_gutter,
                    rows.iter().filter_map(|row| row.as_ref().ok()?.current),
                    pane_focused,
                    current_selection,
                ),
            )
        };
        self.published.remember_view(pane, documents);
        if section_focused {
            let (text, view_id) = if self.focus.is_baseline() {
                frame.cursor =
                    viewport
                        .source_cursor(&old, old_area.x + old_gutter, &rows, |row| row.original);
                (&self.published.index, BASELINE_VIEW)
            } else {
                frame.cursor = viewport.source_cursor(
                    &current,
                    current_area.x + current_gutter,
                    &rows,
                    |row| row.current,
                );
                (self.displayed_text(documents).unwrap(), pane.view_id)
            };
            frame.cursor = frame.cursor.or_else(|| {
                viewport.folded_cursor(self.section_cursor(documents, viewport.layout), &rows)
            });
            frame.cursor_shape = CursorShape::for_mode(text.view(view_id).mode());
            frame.prompt = text.pending_input(view_id);
            if frame.cursor.is_some()
                && !matches!(self.section_folds.cursor, FoldCursor::Marker(..))
            {
                self.section_folds.visible_cursor_version = self
                    .published
                    .current
                    .as_ref()
                    .map(|current| current.compared.version);
            }
        }
        self.baseline_hit.area = Some(old_area);
        self.baseline_hit.gutter = old_gutter;
        self.baseline_hit.header_rows = 0;
        self.baseline_hit.positions.clear();
        self.worktree.area = Some(current_area);
        self.worktree.gutter = current_gutter;
        self.worktree.header_rows = 0;
        self.worktree.positions.clear();
        self.unified = unified_rows.map(|rows| UnifiedViewport {
            scroll: self.section_unfolded_row(viewport.layout, viewport.first_display_row),
            rows,
            ..UnifiedViewport::default()
        });

        let staged_marker = self.staged_marker();
        let file_marker = match viewport.file_side {
            Some(DiffSide::Staged) if documents.modified(pane.buffer_id) == Some(false) => {
                Some(HunkMarker::Staged)
            }
            Some(DiffSide::Unstaged) => Some(HunkMarker::Unstaged),
            _ => None,
        };
        let mut old = old.rows.into_iter().zip(old.hit_positions);
        let mut current = current.rows.into_iter().zip(current.hit_positions);
        for (offset, row) in rows.into_iter().enumerate() {
            let y = viewport.screen_y(offset);
            let row = match row {
                Ok(row) => row,
                Err(_) => {
                    let marker = FrameRow {
                        spans: vec![span("+", "linenr")],
                    };
                    put_row(frame, PreviewArea { y, ..viewport.body }, marker);
                    self.baseline_hit.positions.push(None);
                    self.worktree.positions.push(None);
                    continue;
                }
            };
            let (old_line, mut old_hit) = row.original.and_then(|_| old.next()).unzip();
            let (current_line, mut current_hit) = row.current.and_then(|_| current.next()).unzip();
            let mut before = old_line.unwrap_or_default();
            let mut after = current_line.unwrap_or_default();
            let marker = row.hunk.and_then(|index| {
                file_marker.or_else(|| {
                    self.published
                        .combined
                        .as_ref()
                        .map_or(staged_marker, |combined| Some(combined.marker(index)))
                })
            });
            let diff = self.published.section_diff.as_ref().filter(|_| row.changed);
            for (line, positions, output, hit, width, gutter, change) in [
                (
                    row.original,
                    &numbers.original,
                    &mut before,
                    old_hit.as_deref(),
                    old_area.width,
                    old_gutter,
                    ChangedLine::Deleted,
                ),
                (
                    row.current,
                    &numbers.current,
                    &mut after,
                    current_hit.as_deref(),
                    current_area.width,
                    current_gutter,
                    ChangedLine::Added,
                ),
            ] {
                let Some(line) = line else {
                    if split && (row.original.is_some() || row.current.is_some()) {
                        let interior = row.interior_gap;
                        let style = interior.then(|| change.with_marker(marker));
                        output.spans.push(crate::presentation::diff_filler(
                            viewport.filler_char,
                            if interior { width - gutter } else { width },
                            style,
                        ));
                        if interior {
                            prepend_gutter(output, None, gutter, Some(change), marker);
                        }
                    }
                    continue;
                };
                let number = (!row.continuation).then(|| {
                    let position = if !split && !row.changed {
                        row.current
                            .and_then(|current| numbers.current.position(current))
                    } else {
                        positions.position(line)
                    };
                    position.map_or(line + 1, |pos| numbers.numbering.number_at(line + 1, pos))
                });
                if comparison_ready && let (Some(diff), Some(hit)) = (diff, hit) {
                    let ranges = diff.inline_change(row.replacement_start, line, change);
                    change.with_marker(marker).paint_ranges(
                        &mut output.spans,
                        width - gutter,
                        hit,
                        &ranges,
                    );
                    prepend_gutter(output, number, gutter, Some(change), marker);
                } else {
                    render_line(
                        output,
                        number,
                        width,
                        gutter,
                        row.hunk.map(|_| change),
                        marker,
                    );
                }
            }
            if !split
                && !row.changed
                && comparison_ready
                && let (Some(original), Some(modified), Some(old_hit), Some(current_hit)) =
                    (row.original, row.current, &mut old_hit, &mut current_hit)
            {
                let from = self.published.index.line_to_char(original);
                let to = self
                    .displayed_text(documents)
                    .unwrap()
                    .line_to_char(modified);
                let (target, source, from, to) = if show_original_context {
                    (current_hit, old_hit, from, to)
                } else {
                    (old_hit, current_hit, to, from)
                };
                target.clear();
                target.extend(source.iter().map(|position| position - from + to));
            }
            // A shorter wrapped side still belongs to its source line. Map clicks
            // in its padding to the line end without inserting selectable text.
            if !stale
                && let Some((source, line)) = row.padding
                && let Some(text) = self.section_source(documents, source)
            {
                let end = if line + 1 < text.line_count() {
                    text.previous_grapheme_boundary(text.line_to_char(line + 1))
                } else {
                    text.rope().len_chars()
                };
                match source {
                    SectionSource::Baseline => {
                        old_hit = Some(vec![end; old_area.width - old_gutter]);
                    }
                    SectionSource::Current => {
                        current_hit = Some(vec![end; current_area.width - current_gutter]);
                    }
                }
            }
            self.baseline_hit.positions.push(old_hit);
            self.worktree.positions.push(current_hit);
            if split {
                put_row(frame, PreviewArea { y, ..old_area }, before);
                put_row(frame, PreviewArea { y, ..current_area }, after);
            } else {
                let row = if row.current.is_none() || (!row.changed && show_original_context) {
                    before
                } else {
                    after
                };
                put_row(frame, PreviewArea { y, ..viewport.body }, row);
            }
        }
    }
}
