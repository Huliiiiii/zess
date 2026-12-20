use super::*;
use zess_plugin::ProjectDiffFoldCommand;
use zess_protocol::workspace_view::SectionPosition;
use zess_ui::SELECTION_STYLE;

#[derive(Clone, Copy)]
struct SectionRow {
    indentation: Option<(usize, usize, &'static str)>,
    replacement: bool,
    original: Option<usize>,
    current: Option<usize>,
    changed: bool,
}

impl SectionRow {
    fn compare_indentation(&mut self, original: &TextBuffer, current: &TextBuffer) {
        let (Some(a), Some(b)) = (self.original, self.current) else {
            return;
        };
        if self.changed {
            return;
        }
        let old = original.rope().line(a);
        let new = current.rope().line(b);
        let indent = |c: &char| matches!(c, ' ' | '\t');
        if old
            .chars()
            .take_while(indent)
            .eq(new.chars().take_while(indent))
        {
            return;
        }
        let measure = |text: &TextBuffer, line| {
            let tab = text.tab_width();
            text.rope()
                .line(line)
                .chars()
                .take_while(indent)
                .fold((0, 0), |(n, col), c| {
                    let width = if c == '\t' { tab - col % tab } else { 1 };
                    (n + 1, col + width)
                })
        };
        let (from, left) = measure(original, a);
        let (to, right) = measure(current, b);
        let arrow = match left.cmp(&right) {
            std::cmp::Ordering::Less => "→",
            std::cmp::Ordering::Greater => "←",
            std::cmp::Ordering::Equal => "↔",
        };
        self.indentation = Some((from, to, arrow));
    }

    fn map_column(self, column: usize, baseline: bool) -> usize {
        let Some((old, new, _)) = self.indentation else {
            return column;
        };
        let (from, to) = if baseline { (old, new) } else { (new, old) };
        if column < from {
            column.min(to)
        } else {
            column - from + to
        }
    }

    fn at(changes: &[AlignedChange], row: usize, layout: Layout) -> Self {
        let next = changes.partition_point(|change| match layout {
            Layout::Unified => change.display.end <= row,
            Layout::Split => change.split.end <= row,
        });
        let replacement = changes.get(next).is_some_and(|change| {
            section_diff::is_replacement(&change.lines)
                && match layout {
                    Layout::Unified => change.display.contains(&row),
                    Layout::Split => change.split.contains(&row),
                }
        });
        if matches!(layout, Layout::Unified) {
            let unified = UnifiedRow::at(changes, row);
            return Self {
                indentation: None,
                replacement,
                original: unified.original(),
                current: unified.current(),
                changed: !matches!(
                    unified,
                    UnifiedRow::Current {
                        original: Some(_),
                        ..
                    }
                ),
            };
        }
        if let Some(change) = changes.get(next)
            && change.split.contains(&row)
        {
            let offset = row - change.split.start;
            return Self {
                indentation: None,
                replacement,
                original: change.lines.original.clone().nth(offset),
                current: change.lines.modified.clone().nth(offset),
                changed: true,
            };
        }
        let (original, current, end) = next.checked_sub(1).map_or((0, 0, 0), |i| {
            let change = &changes[i];
            (
                change.lines.original.end,
                change.lines.modified.end,
                change.split.end,
            )
        });
        let offset = row - end;
        Self {
            indentation: None,
            replacement,
            original: Some(original + offset),
            current: Some(current + offset),
            changed: false,
        }
    }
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
    default_open: bool,
    // Navigation and closing a fold may put the caret on its marker.
    cursor_on_closed_fold: Option<(bool, usize)>,
}

impl SectionFolds {
    pub(super) fn rebuild(
        &mut self,
        changes: &[AlignedChange],
        projected: &[AlignedChange],
        old_lines: usize,
        current_lines: usize,
    ) {
        const CONTEXT: usize = 3;
        const MINIMUM_FOLD: usize = 3;

        let previous = std::mem::take(&mut self.folds);
        let Some(last) = changes.last() else {
            return;
        };
        let old_end = old_lines
            .min(last.lines.original.end + current_lines.saturating_sub(last.lines.modified.end));
        let mut hidden_before = 0;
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
            if original.len() >= MINIMUM_FOLD {
                let first = previous.partition_point(|fold| fold.original.end <= original.start);
                let overridden = previous[first..]
                    .iter()
                    .take_while(|fold| fold.original.start < original.end)
                    .any(|fold| fold.open != self.default_open);
                let offset = original.start - previous_original_end;
                let fold = SectionFold {
                    modified_start: previous_modified_end + offset,
                    split_start: section_source_row(projected, Layout::Split, original.start, true),
                    unified_start: section_source_row(
                        projected,
                        Layout::Unified,
                        original.start,
                        true,
                    ),
                    original,
                    hidden_before,
                    open: self.default_open != overridden,
                };
                hidden_before += fold.hidden_rows();
                self.folds.push(fold);
            }
            if let Some(change) = changes.get(index) {
                previous_original_end = change.lines.original.end;
                previous_modified_end = change.lines.modified.end;
                preceding_context = CONTEXT;
            }
        }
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
        let mut hidden = self.folds.get(start).map_or(0, |fold| fold.hidden_before);
        for fold in &mut self.folds[start..] {
            fold.hidden_before = hidden;
            hidden += fold.hidden_rows();
        }
    }

    fn set_open(&mut self, index: usize, open: bool) {
        self.folds[index].open = open;
        self.reproject(index);
    }

    fn set_all_open(&mut self, open: bool) {
        self.default_open = open;
        self.cursor_on_closed_fold = None;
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
}

impl SectionViewport {
    const fn display_rows(self) -> Range<usize> {
        self.first_display_row..self.first_display_row + self.body.height
    }

    fn source_areas(self) -> (PreviewArea, PreviewArea) {
        match self.layout {
            Layout::Split => self.body.split_preview(),
            Layout::Unified => (self.body, self.body),
        }
    }

    const fn screen_y(self, offset: usize) -> usize {
        self.body.y + offset
    }

    fn project_rows(
        self,
        changes: &[AlignedChange],
        folds: Option<&SectionFolds>,
        old_lines: usize,
        current_lines: usize,
    ) -> Vec<Result<SectionRow, usize>> {
        self.display_rows()
            .map(|display_row| {
                let unfolded_row = if let Some(folds) = folds {
                    folds.raw_row(self.layout, display_row)?
                } else {
                    display_row
                };
                let mut row = SectionRow::at(changes, unfolded_row, self.layout);
                row.original = row.original.filter(|&line| line < old_lines);
                row.current = row.current.filter(|&line| line < current_lines);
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
    if matches!(layout, Layout::Unified) {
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

fn visible_source_runs(lines: impl Iterator<Item = usize>) -> Vec<Range<usize>> {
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
    runs
}

pub(crate) enum SectionSelection {
    Source {
        source: SectionSource,
        range: Range<usize>,
    },
    Unified {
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

        let baseline = source == SectionSource::Baseline;
        let relative_start = row.map_column(selected_start - start, baseline);
        let relative_end = row.map_column(selected_end - start, baseline);
        let other_start = other.line_to_char(other_line);
        mapped.push(other_start + relative_start..other_start + relative_end);
    }
    mapped
}

fn selects_fold(text: &TextBuffer, selection: &Range<usize>, lines: Range<usize>) -> bool {
    let start = text.line_to_char(lines.start);
    let end = text.line_to_char(lines.end);
    start.max(selection.start) < end.min(selection.end)
}

#[derive(Clone, Copy)]
pub(crate) enum ProjectHunk {
    Staged { baseline: bool, line: usize },
    Unstaged { baseline: bool, line: usize },
    Overlap,
}

impl ProjectHunk {
    const fn marker(self) -> HunkMarker {
        match self {
            Self::Staged { .. } => HunkMarker::Staged,
            Self::Unstaged { .. } => HunkMarker::Unstaged,
            Self::Overlap => HunkMarker::Overlap,
        }
    }
}

fn project_hunk_at(
    changes: &[AlignedChange],
    hunks: &[ProjectHunk],
    row: usize,
    layout: Layout,
) -> Option<ProjectHunk> {
    let rows = |change: &AlignedChange| match layout {
        Layout::Unified => change.display.start..change.display.end.max(change.display.start + 1),
        Layout::Split => change.split.start..change.split.end.max(change.split.start + 1),
    };
    let index = changes.partition_point(|change| rows(change).end <= row);
    rows(changes.get(index)?)
        .contains(&row)
        .then_some(hunks[index])
}

enum StagedComparison {
    Published(Rc<[AlignedChange]>),
    Optimistic(u64),
    Confirmed,
}

pub(crate) struct CombinedSection {
    pub(crate) editor: Editor,
    staged: StagedComparison,
    unstaged: Rc<[AlignedChange]>,
    pub(crate) hunks: Vec<ProjectHunk>,
}

impl CombinedSection {
    pub(crate) fn selected_staged_patch(
        &self,
        staged: &Editor,
        documents: &Documents,
    ) -> Result<Option<PagePatch>> {
        ensure!(
            self.editor.section_layout_ready(documents),
            "wait for the Git comparison to finish"
        );
        if self.editor.is_worktree_deleted() {
            ensure!(
                self.hunks
                    .iter()
                    .all(|hunk| matches!(hunk, ProjectHunk::Unstaged { .. })),
                "open the unstaged comparison to select the deleted file's Index text"
            );
            self.editor.stage_worktree_deletion()?;
            return Ok(None);
        }
        let lines = self.editor.selected_lines(documents)?;
        let mut unstaged = false;
        let mut patch = None;
        for (change, hunk) in self.editor.changes.iter().zip(&self.hunks) {
            let rows = change.lines.modified.clone();
            if rows.is_empty() || !intersects_selection(&rows, &lines) {
                continue;
            }
            match *hunk {
                ProjectHunk::Overlap => anyhow::bail!(
                    "the selection contains overlapping edits; open the exact Git comparison"
                ),
                ProjectHunk::Unstaged { .. } => {
                    ensure!(
                        change.lines.allows_partial_staging() || selection_covers(&lines, rows),
                        "select the entire replacement to stage it"
                    );
                    unstaged = true;
                }
                ProjectHunk::Staged { baseline, line } => {
                    ensure!(
                        selection_covers(&lines, rows),
                        "select the entire staged hunk or clear the selection"
                    );
                    let source = if baseline {
                        SectionSource::Baseline
                    } else {
                        SectionSource::Current
                    };
                    let (revision, target, hunk) = staged
                        .staged_hunk_at(source, line, documents)
                        .map_err(anyhow::Error::msg)?;
                    patch
                        .get_or_insert_with(|| PagePatch {
                            revision,
                            side: DiffSide::Staged,
                            target: target.clone(),
                            rows: Vec::new(),
                        })
                        .rows
                        .push(hunk.rows.clone());
                }
            }
        }
        ensure!(unstaged || patch.is_some(), "select a Git change");
        ensure!(
            !unstaged || patch.is_none(),
            "the selection contains staged and unstaged edits; open the exact Git comparison"
        );
        Ok(patch)
    }

    pub(crate) fn hunk(&self, documents: &Documents, layout: Layout) -> Option<ProjectHunk> {
        if !self.editor.section_layout_ready(documents) {
            return None;
        }
        project_hunk_at(
            &self.editor.changes,
            &self.hunks,
            section_source_row(
                &self.editor.changes,
                layout,
                self.editor.section_source_cursor(documents),
                self.editor.focus.is_baseline(),
            ),
            layout,
        )
    }

    pub(crate) fn render(
        &mut self,
        frame: &mut Frame,
        documents: &mut Documents,
        viewport: SectionViewport,
        section_focused: bool,
        selection: Option<&SectionSelection>,
    ) {
        self.editor.render_project_section(
            frame,
            documents,
            viewport,
            section_focused,
            selection,
            Some(&self.hunks),
        );
    }

    pub(crate) fn matches_sources(&self, staged: &Editor, unstaged: &Editor) -> bool {
        matches!(&self.staged, StagedComparison::Published(changes) if Rc::ptr_eq(changes, &staged.changes))
            && Rc::ptr_eq(&self.unstaged, &unstaged.changes)
            && unstaged.pending_baseline.is_none()
            && unstaged.optimistic_index().is_none()
    }

    pub(crate) const fn is_optimistic(&self) -> bool {
        !matches!(self.staged, StagedComparison::Published(_))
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
            String::new(),
            unstaged.target.clone(),
            Source::Worktree(identity.clone()),
            &unstaged.index.text(),
        );
        replacement.changes = unstaged.changes.clone();
        replacement.compared_document = unstaged.compared_document;
        replacement.comparison_lines = unstaged.comparison_lines.clone();
        replacement.section_folds = unstaged.section_folds.clone();
        replacement.section_diff = unstaged.section_diff.clone();
        let editor = std::mem::replace(unstaged, replacement);
        let (_, hunks) = combine_project_changes(&[], &editor.changes);
        Some(Self {
            staged: StagedComparison::Confirmed,
            unstaged: editor.changes.clone(),
            editor,
            hunks,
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
            && Rc::ptr_eq(&self.unstaged, &unstaged.changes)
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
        let head;
        let predicted;
        let (baseline, changes, staged) = if let Some(index) = unstaged.optimistic_index() {
            predicted = AlignedChange::project(index.staged.clone());
            (
                index.head.as_ref().unwrap_or(&index.baseline).as_str(),
                predicted.as_slice(),
                StagedComparison::Optimistic(index.sequence),
            )
        } else {
            let staged = staged?;
            // Only compose snapshots that share the exact same Index text.
            if documents.text(staged.pane.buffer_id)?.rope() != unstaged.index.rope() {
                return None;
            }
            head = staged.index.text();
            (
                head.as_str(),
                staged.changes.as_ref(),
                StagedComparison::Published(staged.changes.clone()),
            )
        };
        let (changes, hunks) = combine_project_changes(changes, &unstaged.changes);
        // The worktree may see a newer Index before the staged comparison arrives.
        // Keep the displayed editor and its cursor until both sources agree.
        let mut editor = if let Some(previous) = take_previous() {
            let mut editor = previous.editor;
            if matches!(source, Source::WorktreeDeletion(_)) {
                editor.focus = DiffFocus::Baseline;
            }
            editor.source = source;
            if editor.index.rope() != baseline {
                editor.index.replace_readonly(baseline).ok()?;
            }
            editor
        } else {
            Editor::new_comparison(
                unstaged.pane,
                String::new(),
                unstaged.target.clone(),
                source,
                baseline,
            )
        };
        editor.pane = unstaged.pane;
        editor.compared_document = unstaged.compared_document;
        editor.changes = AlignedChange::project(changes).into();
        editor.sync_section_fold_default(folds_open);
        editor.rebuild_section(documents.text(editor.pane.buffer_id)?, true);
        Some(Self {
            editor,
            staged,
            unstaged: unstaged.changes.clone(),
            hunks,
        })
    }
}

fn combine_project_changes(
    staged: &[AlignedChange],
    unstaged: &[AlignedChange],
) -> (Vec<LineChange>, Vec<ProjectHunk>) {
    let staged = staged.iter().map(|change| {
        let change = &change.lines;
        let baseline = !change.original.is_empty();
        let line = if baseline {
            change.original.start
        } else {
            change.modified.start
        };
        (
            change.modified.clone(),
            change.original.len(),
            change.modified.len(),
            ProjectHunk::Staged { baseline, line },
        )
    });
    let unstaged = unstaged.iter().map(|change| {
        let change = &change.lines;
        let baseline = change.modified.is_empty();
        let line = if baseline {
            change.original.start
        } else {
            change.modified.start
        };
        (
            change.original.clone(),
            change.original.len(),
            change.modified.len(),
            ProjectHunk::Unstaged { baseline, line },
        )
    });
    let mut staged = staged.peekable();
    let mut unstaged = unstaged.peekable();
    let mut changes = Vec::new();
    let mut hunks = Vec::new();
    let mut old_end = 0;
    let mut index_end = 0;
    let mut live_end = 0;

    while let Some((mut index, before, after, mut stage)) = match (staged.peek(), unstaged.peek()) {
        (Some(left), Some(right)) if left.0.start <= right.0.start => staged.next(),
        (_, Some(_)) => unstaged.next(),
        (Some(_), None) => staged.next(),
        (None, None) => None,
    } {
        let mut old_delta = 0;
        let mut live_delta = 0;
        let mut accumulate = |before: usize, after: usize, stage: ProjectHunk| match stage {
            ProjectHunk::Staged { .. } => {
                old_delta += before
                    .checked_signed_diff(after)
                    .expect("the staged line count change fits an isize");
            }
            ProjectHunk::Unstaged { .. } => {
                live_delta += after
                    .checked_signed_diff(before)
                    .expect("the unstaged line count change fits an isize");
            }
            ProjectHunk::Overlap => unreachable!("source comparisons carry one staging side"),
        };
        accumulate(before, after, stage);
        loop {
            let (take_staged, next_index) = match (staged.peek(), unstaged.peek()) {
                (Some(left), Some(right)) if left.0.start <= right.0.start => (true, &left.0),
                (_, Some(right)) => (false, &right.0),
                (Some(left), None) => (true, &left.0),
                (None, None) => break,
            };
            // A zero-width change at a shared boundary is ambiguous in the combined view.
            if next_index.start > index.end
                || (next_index.start == index.end && !next_index.is_empty() && !index.is_empty())
            {
                break;
            }
            let (next, before, after, next_stage) = if take_staged {
                staged.next()
            } else {
                unstaged.next()
            }
            .expect("the next source change was inspected before advancing");
            index.end = index.end.max(next.end);
            accumulate(before, after, next_stage);
            stage = ProjectHunk::Overlap;
        }

        let gap = index.start - index_end;
        let original = old_end + gap;
        let modified = live_end + gap;
        old_end = (original + index.len())
            .checked_add_signed(old_delta)
            .expect("the Index interval contains the staged lines whose length is replaced");
        live_end = (modified + index.len())
            .checked_add_signed(live_delta)
            .expect("the Index interval contains the unstaged lines whose length is replaced");
        index_end = index.end;
        changes.push(LineChange {
            original: original..old_end,
            modified: modified..live_end,
        });
        hunks.push(stage);
    }
    (changes, hunks)
}

impl Editor {
    fn rebuild_section(&mut self, document: &TextBuffer, combined: bool) {
        self.section_diff = self
            .changes
            .iter()
            .any(|change| section_diff::is_replacement(&change.lines))
            .then(|| {
                Rc::new(section_diff::SectionDiff::new(
                    &self.index,
                    document,
                    &self.changes,
                    combined,
                ))
            });
        self.section_folds.rebuild(
            &self.changes,
            self.section_diff
                .as_ref()
                .map_or(&self.changes, |diff| &diff.changes),
            self.index.line_count(),
            document.line_count(),
        );
    }

    pub(crate) fn poll_section(&mut self, documents: &Documents) -> bool {
        let previous = self.changes.clone();
        let changed = self.poll_comparison(documents);
        if !Rc::ptr_eq(&previous, &self.changes) {
            self.rebuild_section(documents.text(self.pane.buffer_id).unwrap(), false);
        }
        changed
    }

    pub(crate) fn poll_section_syntax(&mut self) -> bool {
        self.index.poll_syntax()
    }

    pub(crate) fn map_section_line(
        &self,
        source: SectionSource,
        line: usize,
        documents: &Documents,
    ) -> usize {
        let mut mapped = line;
        if !self.section_layout_ready(documents) {
            return line;
        }
        for change in self.section_changes(documents) {
            let (before, after) = match source {
                SectionSource::Baseline => (&change.lines.original, &change.lines.modified),
                SectionSource::Current => (&change.lines.modified, &change.lines.original),
            };
            if line < before.start {
                break;
            }
            if before.contains(&line) {
                return after.start;
            }
            let offset = line - before.end;
            mapped = after.end + offset;
        }
        mapped
    }

    pub(crate) fn baseline_text(&self) -> String {
        self.index.text()
    }

    fn comparison_matches_document(&self, documents: &Documents) -> bool {
        documents
            .text(self.pane.buffer_id)
            .is_some_and(|document| self.compared_document == Some(ComparedDocument::new(document)))
    }

    pub(crate) fn section_layout_ready(&self, documents: &Documents) -> bool {
        self.pending_baseline.is_none() && self.comparison_matches_document(documents)
    }

    pub(crate) fn section_geometry_available(&self, documents: &Documents) -> bool {
        documents
            .line_count(self.pane.buffer_id)
            .is_some_and(|lines| self.can_render_comparison(lines))
    }

    fn section_mode<'a>(&'a self, documents: &'a Documents) -> &'a str {
        if self.focus.is_baseline() {
            self.index.view(BASELINE_VIEW).mode()
        } else {
            documents
                .mode(self.pane.buffer_id, self.pane.view_id)
                .unwrap_or("normal")
        }
    }

    fn section_changes(&self, documents: &Documents) -> &[AlignedChange] {
        if self.section_geometry_available(documents) {
            self.projected_changes()
        } else {
            &[]
        }
    }

    pub(crate) fn section_len(&self, documents: &Documents, layout: Layout) -> usize {
        if matches!(layout, Layout::Unified) && self.is_worktree_deleted() {
            return self.index.line_count();
        }
        let current = documents.line_count(self.pane.buffer_id).unwrap_or(1);
        let offset = self.section_changes(documents).last().map_or(0, |change| {
            let end = match layout {
                Layout::Split => change.split.end,
                Layout::Unified => change.display.end,
            };
            end - change.lines.modified.end
        });
        let hidden = if self.section_geometry_available(documents) {
            self.section_folds.hidden_rows()
        } else {
            0
        };
        current + offset - hidden
    }

    pub(crate) fn section_position(&self, documents: &Documents) -> SectionPosition {
        let folds = &self.section_folds;
        SectionPosition {
            baseline: self.index.view(BASELINE_VIEW).workspace_state(),
            focus: self.focus,
            current: if matches!(self.source, Source::Staged { .. }) {
                documents.view_state(self.pane.buffer_id, self.pane.view_id)
            } else {
                None
            },
            fold_overrides: folds
                .folds
                .iter()
                .filter(|fold| fold.open != folds.default_open)
                .map(|fold| fold.original.clone())
                .collect(),
            cursor_on_closed_fold: folds.cursor_on_closed_fold,
        }
    }

    pub(crate) fn restore_section_from(&mut self, previous: &Self, documents: &mut Documents) {
        self.restore_section_position(previous.section_position(documents), documents);
        if let Ok((source, line)) = previous.cursor_source_line(documents)
            && let Some(text) = previous.section_source(documents, source)
            && self.cursor_source_line(documents).ok() != Some((source, line))
        {
            let view = if source == SectionSource::Baseline {
                BASELINE_VIEW
            } else {
                previous.pane.view_id
            };
            let column = text.vertical_column(view);
            let source = if self.is_worktree_deleted() {
                SectionSource::Baseline
            } else {
                source
            };
            let lines = self
                .section_source(documents, source)
                .expect("the replacement section has loaded")
                .line_count();
            let line = line.min(lines.saturating_sub(1));
            self.goto_vertical_point(documents, source, line, column);
        }
    }

    pub(crate) fn restore_section_position(
        &mut self,
        mut position: SectionPosition,
        documents: &mut Documents,
    ) {
        let state = &mut position.baseline;
        let length = self.index.rope().len_chars();
        for range in &mut state.ranges {
            range.anchor = range.anchor.min(length);
            range.head = range.head.min(length);
        }
        self.index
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
        let folds = &mut self.section_folds;
        folds.cursor_on_closed_fold = position.cursor_on_closed_fold;
        for fold in &mut folds.folds {
            let overridden = position
                .fold_overrides
                .iter()
                .any(|range| range.start < fold.original.end && fold.original.start < range.end);
            fold.open = folds.default_open != overridden;
        }
        folds.reproject(0);
    }

    fn section_source_cursor(&self, documents: &Documents) -> usize {
        if self.focus.is_baseline() {
            self.index.view(BASELINE_VIEW).cursor().0
        } else {
            documents
                .position(self.pane.buffer_id, self.pane.view_id)
                .unwrap_or_default()
                .0
        }
    }

    fn section_cursor_raw(&self, documents: &Documents, layout: Layout) -> usize {
        section_source_row(
            self.section_changes(documents),
            layout,
            self.section_source_cursor(documents),
            self.focus.is_baseline(),
        )
    }

    pub(crate) fn section_display_row(
        &self,
        documents: &Documents,
        layout: Layout,
        raw: usize,
    ) -> usize {
        if self.section_geometry_available(documents) {
            self.section_folds.display_row(layout, raw)
        } else {
            raw
        }
    }

    pub(crate) fn section_cursor(&self, documents: &Documents, layout: Layout) -> usize {
        self.section_display_row(
            documents,
            layout,
            self.section_cursor_raw(documents, layout),
        )
    }

    fn section_raw_row(
        &self,
        documents: &Documents,
        layout: Layout,
        row: usize,
    ) -> Result<usize, usize> {
        if self.section_geometry_available(documents) {
            self.section_folds.raw_row(layout, row)
        } else {
            Ok(row)
        }
    }

    pub(crate) fn section_unfolded_row(
        &self,
        documents: &Documents,
        layout: Layout,
        row: usize,
    ) -> usize {
        self.section_raw_row(documents, layout, row)
            .unwrap_or_else(|index| self.section_folds.folds[index].start(layout))
    }

    pub(crate) fn section_top_line(
        &self,
        documents: &Documents,
        layout: Layout,
        row: usize,
    ) -> Option<(SectionSource, usize)> {
        let row = self.section_unfolded_row(documents, layout, row);
        let entry = SectionRow::at(self.section_changes(documents), row, layout);
        if let Some(line) = entry
            .original
            .filter(|&line| line < self.index.line_count())
        {
            return Some((SectionSource::Baseline, line));
        }
        let lines = documents.line_count(self.pane.buffer_id)?;
        entry
            .current
            .filter(|&line| line < lines)
            .map(|line| (SectionSource::Current, line))
    }

    pub(crate) fn section_top_row(
        &self,
        documents: &Documents,
        layout: Layout,
        (source, line): (SectionSource, usize),
    ) -> usize {
        let baseline = source == SectionSource::Baseline;
        let lines = if baseline {
            self.index.line_count()
        } else {
            documents.line_count(self.pane.buffer_id).unwrap_or(1)
        };
        let line = line.min(lines.saturating_sub(1));
        let raw = section_source_row(self.section_changes(documents), layout, line, baseline);
        self.section_display_row(documents, layout, raw)
    }

    pub(crate) fn expand_section_row(
        &mut self,
        documents: &Documents,
        layout: Layout,
        row: usize,
    ) -> bool {
        let Err(index) = self.section_raw_row(documents, layout, row) else {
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

    pub(crate) fn keep_section_cursor_on_fold(&mut self, documents: &Documents, layout: Layout) {
        let row = self.section_cursor(documents, layout);
        self.section_folds.cursor_on_closed_fold =
            self.section_raw_row(documents, layout, row).err().map(|_| {
                (
                    self.focus.is_baseline(),
                    self.section_source_cursor(documents),
                )
            });
    }

    pub(crate) fn reveal_section_cursor(&mut self, documents: &Documents, layout: Layout) {
        let cursor = (
            self.focus.is_baseline(),
            self.section_source_cursor(documents),
        );
        if self.section_folds.cursor_on_closed_fold == Some(cursor)
            && self.section_mode(documents) == "normal"
        {
            return;
        }
        self.section_folds.cursor_on_closed_fold = None;

        let row = self.section_cursor(documents, layout);
        self.expand_section_row(documents, layout, row);
    }

    fn is_split_deletion(&self, line: usize) -> bool {
        let next = self
            .changes
            .partition_point(|change| change.lines.original.end <= line);
        self.changes.get(next).is_some_and(|change| {
            change.lines.modified.is_empty() && change.lines.original.contains(&line)
        })
    }

    pub(crate) fn follows_current(&self) -> bool {
        match self.focus {
            DiffFocus::Current => true,
            DiffFocus::Baseline => false,
            DiffFocus::SplitDeletion => {
                self.is_split_deletion(self.index.view(BASELINE_VIEW).cursor().0)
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
        if layout == Layout::Split
            && self.section_geometry_available(documents)
            && let Some(diff) = &self.section_diff
        {
            return &diff.split_deletions;
        }
        self.section_changes(documents)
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
                raw.min(self.index.line_count() - 1),
            );
        }
        let changes = self.section_changes(documents);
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

    pub(crate) fn section_motion(
        &self,
        documents: &Documents,
        layout: Layout,
        down: bool,
        count: usize,
    ) -> Option<(SectionSource, usize)> {
        if !self.section_geometry_available(documents) {
            return None;
        }
        let changes = self.motion_changes(documents, layout);
        let row = display_row(
            changes,
            self.section_source_cursor(documents),
            self.focus.is_baseline(),
        );
        let lines = if self.is_worktree_deleted() {
            self.index.line_count()
        } else {
            documents.line_count(self.pane.buffer_id)?
                + changes
                    .last()
                    .map_or(0, |change| change.display.end - change.lines.modified.end)
        };
        let distance = self
            .section_folds
            .distance(row, count, lines, down, |fold| {
                let start = match layout {
                    Layout::Unified => fold.unified_start,
                    Layout::Split => display_row(changes, fold.modified_start, false),
                };
                start..start + fold.original.len()
            });
        if distance == 0 {
            return None;
        }
        let raw = if down { row + distance } else { row - distance };
        if self.is_worktree_deleted() {
            return Some((SectionSource::Baseline, raw));
        }
        Some(match UnifiedRow::at(changes, raw) {
            UnifiedRow::Current { line, .. } => (SectionSource::Current, line),
            UnifiedRow::Removed(line) => (SectionSource::Baseline, line),
        })
    }

    pub(crate) fn at_section_edge(&self, documents: &Documents, down: bool) -> bool {
        self.section_mode(documents) == "normal" && self.at_section_source_edge(documents, down)
    }

    pub(crate) fn at_section_source_edge(&self, documents: &Documents, down: bool) -> bool {
        let (row, text) = if self.focus.is_baseline() {
            let view = self.index.view(BASELINE_VIEW);
            (view.cursor().0, &self.index)
        } else {
            let pane = self.pane;
            let Some((row, _)) = documents.position(pane.buffer_id, pane.view_id) else {
                return false;
            };
            let Some(text) = documents.text(pane.buffer_id) else {
                return false;
            };
            (row, text)
        };
        let mut lines = text.line_count();
        // Helix's vertical selection cannot extend into an empty final line.
        if down
            && lines > 1
            && self.section_mode(documents) == "select"
            && text.rope().line(lines - 1).len_chars() == 0
        {
            lines -= 1;
        }

        if self.section_geometry_available(documents) {
            self.section_folds
                .source_distance(self.focus.is_baseline(), row, 1, lines, down)
                == 0
        } else if down {
            row + 1 >= lines
        } else {
            row == 0
        }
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
            if !matches!(self.index.view(BASELINE_VIEW).mode(), "normal" | "select") {
                return Ok(false);
            }
            let lines = self.index.line_count();
            self.index
                .execute_with_vertical_distance(BASELINE_VIEW, command, &|row, count| {
                    folds.source_distance(baseline, row, count, lines, down)
                })?;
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
        self.section_raw_row(documents, layout, row)
            .unwrap_or_else(|index| {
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
        let changes = self.section_changes(documents);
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
            } else if matches!(layout, Layout::Split) {
                change.lines.modified.end
            } else {
                change.lines.modified.start
            }
        });
        if baseline {
            if !self.focus.is_baseline() || self.index.view(BASELINE_VIEW).cursor().0 != line {
                self.index.goto_line(BASELINE_VIEW, line);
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
            self.index.cancel_pending_command(BASELINE_VIEW);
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
                    let baseline = matches!(layout, Layout::Split) && !self.follows_current();
                    self.goto_section_raw_row(documents, layout, row, baseline);
                    self.keep_section_cursor_on_fold(documents, layout);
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
                        self.keep_section_cursor_on_fold(documents, layout);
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
        line: usize,
    ) {
        let row = section_source_row(self.section_changes(documents), layout, line, false);
        let display = if self.section_geometry_available(documents) {
            let display = self.section_folds.display_row(layout, row);
            self.expand_section_row(documents, layout, display);
            self.section_folds.display_row(layout, row)
        } else {
            row
        };
        self.goto_section_row(documents, layout, display, false);
    }

    pub(crate) fn section_source<'a>(
        &'a self,
        documents: &'a Documents,
        source: SectionSource,
    ) -> Option<&'a TextBuffer> {
        match source {
            SectionSource::Baseline => Some(&self.index),
            SectionSource::Current if self.is_worktree_deleted() => None,
            SectionSource::Current => documents.text(self.pane.buffer_id),
        }
    }

    pub(crate) fn selection_crosses_sources(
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
        if source == SectionSource::Baseline {
            return self
                .unified_boundary(documents, layout, source, first, false)
                .0
                != self
                    .unified_boundary(documents, layout, source, second, false)
                    .0;
        }
        let start = text.rope().char_to_line(first.min(second));
        let end = text.rope().char_to_line(first.max(second));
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
                    self.index.line_to_char(changes[i].lines.original.end)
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
                    let current_line = self.map_section_line(source, line, documents);
                    let column = edge - text.line_to_char(line);
                    let end = current.line_to_char(current_line + 1);
                    ((current.line_to_char(current_line) + column).min(end), edge)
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
            self.index.line_to_char(change.lines.original.end) <= original.start
        });
        changes[start..]
            .iter()
            .take_while(move |change| {
                self.index.line_to_char(change.lines.original.start) < original.end
            })
            .filter_map(move |change| {
                let lines = &change.lines;
                let start = self
                    .index
                    .line_to_char(lines.original.start)
                    .max(original.start);
                let end = self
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
        let line = self.index.rope().try_char_to_line(*old.first()?).ok()?;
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
                self.index.select_at(BASELINE_VIEW, position, extend);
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

    pub(crate) fn cross_line_break(
        &mut self,
        documents: &mut Documents,
        source: SectionSource,
        line: usize,
        forward: bool,
    ) {
        self.move_section_cursor(documents, source, |text, view| {
            let offset = if forward {
                text.line_to_char(line)
            } else {
                text.previous_grapheme_boundary(text.line_to_char(line + 1))
            };
            text.select_at(view, offset, false);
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

    fn move_section_cursor(
        &mut self,
        documents: &mut Documents,
        source: SectionSource,
        move_cursor: impl FnOnce(&mut TextBuffer, u64),
    ) {
        match source {
            SectionSource::Baseline => {
                move_cursor(&mut self.index, BASELINE_VIEW);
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
                    self.index.cancel_pending_command(BASELINE_VIEW);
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

    pub(crate) const fn clear_section_hit(&mut self) {
        self.worktree.area = None;
        self.baseline_hit.area = None;
    }

    pub(crate) fn render_section(
        &mut self,
        frame: &mut Frame,
        documents: &mut Documents,
        viewport: SectionViewport,
        section_focused: bool,
        selection: Option<&SectionSelection>,
    ) {
        self.render_project_section(frame, documents, viewport, section_focused, selection, None);
    }

    #[expect(
        clippy::too_many_lines,
        reason = "The section projects one sequence of comparison rows into both panes so folds, selection overlays, gutter markers, and pointer hits use the same row mapping."
    )]
    fn render_project_section(
        &mut self,
        frame: &mut Frame,
        documents: &mut Documents,
        viewport: SectionViewport,
        section_focused: bool,
        selection: Option<&SectionSelection>,
        project_hunks: Option<&[ProjectHunk]>,
    ) {
        let pane = self.pane;
        let Some(current_lines) = documents.line_count(pane.buffer_id) else {
            return;
        };
        let (old_area, current_area) = viewport.source_areas();
        let split = matches!(viewport.layout, Layout::Split);
        let comparison_ready = self.comparison_matches_document(documents);
        let geometry_available = self.can_render_comparison(current_lines);
        let changes = self.section_changes(documents);
        let old_lines = self.index.line_count();
        let mut rows = viewport.project_rows(
            changes,
            geometry_available.then_some(&self.section_folds),
            old_lines,
            current_lines,
        );
        if comparison_ready && self.section_diff.is_some() {
            let current = documents.text(pane.buffer_id).unwrap();
            for row in rows.iter_mut().flatten() {
                row.compare_indentation(&self.index, current);
            }
        }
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
        let old_gutter = gutter_width(
            if split {
                old_lines
            } else {
                old_lines.max(current_lines)
            },
            old_area.width,
        );
        let current_gutter = gutter_width(
            if split {
                current_lines
            } else {
                old_lines.max(current_lines)
            },
            current_area.width,
        );
        let original =
            visible_source_runs(rows.iter().filter_map(|row| row.as_ref().ok()?.original));
        let modified =
            visible_source_runs(rows.iter().filter_map(|row| row.as_ref().ok()?.current));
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
                    let text = documents
                        .text(pane.buffer_id)
                        .expect("the project section has a document");
                    context_selection(*source, range, &self.index, text, &rows)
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
            } else if let Some(SectionSelection::Unified { original, current }) = selection {
                let selected = if split {
                    projected_selection = original
                        .iter()
                        .flat_map(|range| {
                            self.unified_deletions(documents, viewport.layout, range.clone())
                        })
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
        let old = self.index.render_projected(
            BASELINE_VIEW,
            old_area.width - old_gutter,
            original,
            section_focused && self.focus.is_baseline(),
            old_selection,
        );
        let current = documents
            .render_projected(
                pane,
                current_area.width - current_gutter,
                modified,
                section_focused && !self.focus.is_baseline(),
                current_selection,
            )
            .expect("the project section has a document");
        if section_focused {
            let (text, view_id) = if self.focus.is_baseline() {
                frame.cursor =
                    viewport
                        .source_cursor(&old, old_area.x + old_gutter, &rows, |row| row.original);
                (&self.index, BASELINE_VIEW)
            } else {
                frame.cursor = viewport.source_cursor(
                    &current,
                    current_area.x + current_gutter,
                    &rows,
                    |row| row.current,
                );
                (documents.text(pane.buffer_id).unwrap(), pane.view_id)
            };
            frame.cursor = frame.cursor.or_else(|| {
                viewport.folded_cursor(self.section_cursor(documents, viewport.layout), &rows)
            });
            frame.cursor_shape = CursorShape::for_mode(text.view(view_id).mode());
            frame.prompt = text.pending_input(view_id);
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
            scroll: self.section_unfolded_row(
                documents,
                viewport.layout,
                viewport.first_display_row,
            ),
            cursor: Some((
                self.focus.is_baseline(),
                self.section_cursor_raw(documents, viewport.layout),
            )),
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
                Err(index) => {
                    let mut marker = FrameRow {
                        spans: vec![span("+", "linenr")],
                    };
                    let selected = match selection {
                        Some(SectionSelection::Source { source, range }) => Some((*source, range)),
                        Some(SectionSelection::Unified { current, .. }) => current
                            .as_ref()
                            .map(|range| (SectionSource::Current, range)),
                        None => None,
                    };
                    if let Some((source, selection)) = selected {
                        let fold = &self.section_folds.folds[index];
                        let text = self
                            .section_source(documents, source)
                            .expect("a project selection has source text");
                        if selects_fold(
                            text,
                            selection,
                            fold.source_lines(source == SectionSource::Baseline),
                        ) {
                            marker.spans[0].style = SELECTION_STYLE.into();
                        }
                    }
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
            let marker = if file_marker.is_some() && (row.changed || row.indentation.is_some()) {
                file_marker
            } else if let Some(hunks) = project_hunks {
                let raw = row
                    .original
                    .map(|line| (line, true))
                    .or_else(|| row.current.map(|line| (line, false)));
                raw.and_then(|(line, baseline)| {
                    let raw = section_source_row(&self.changes, viewport.layout, line, baseline);
                    project_hunk_at(&self.changes, hunks, raw, viewport.layout)
                })
                .map(ProjectHunk::marker)
            } else if row.changed || row.indentation.is_some() {
                staged_marker
            } else {
                None
            };
            let inline = self
                .section_diff
                .as_ref()
                .filter(|_| row.replacement && comparison_ready);
            for (line, output, hit, width, gutter, change) in [
                (
                    row.original,
                    &mut before,
                    old_hit.as_deref(),
                    old_area.width,
                    old_gutter,
                    ChangedLine::Deleted,
                ),
                (
                    row.current,
                    &mut after,
                    current_hit.as_deref(),
                    current_area.width,
                    current_gutter,
                    ChangedLine::Added,
                ),
            ] {
                let Some(line) = line else { continue };
                if let Some((_, _, arrow)) = row.indentation {
                    prepend_gutter(output, line, gutter, Some(change), marker);
                    if gutter > 0 {
                        output.spans[1].text = arrow.into();
                    }
                } else if let (Some(diff), Some(hit)) = (inline, hit) {
                    let ranges = match change {
                        ChangedLine::Deleted => &diff.removed,
                        ChangedLine::Added => &diff.added,
                    };
                    change.with_marker(marker).paint_ranges(
                        &mut output.spans,
                        width - gutter,
                        hit,
                        ranges,
                    );
                    prepend_gutter(output, line, gutter, Some(change), marker);
                } else {
                    render_line(
                        output,
                        line,
                        width,
                        gutter,
                        row.changed.then_some(change),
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
                let from = self.index.line_to_char(original);
                let to = documents
                    .text(pane.buffer_id)
                    .unwrap()
                    .line_to_char(modified);
                let (target, source, from, to) = if show_original_context {
                    (current_hit, old_hit, from, to)
                } else {
                    (old_hit, current_hit, to, from)
                };
                target.clear();
                target.extend(
                    source.iter().map(|position| {
                        row.map_column(position - from, show_original_context) + to
                    }),
                );
            }
            self.baseline_hit.positions.push(old_hit);
            self.worktree.positions.push(current_hit);
            if split {
                if row.current.is_none()
                    && row
                        .original
                        .is_some_and(|line| self.is_split_deletion(line))
                {
                    ChangedLine::Deleted
                        .with_marker(marker)
                        .paint(&mut after.spans, current_area.width);
                }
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
