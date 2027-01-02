use std::{
    cell::{Ref, RefCell},
    ops::Range,
    path::Path,
    rc::Rc,
    sync::{Arc, mpsc},
    thread,
};

use anyhow::{Context, Result, ensure};
use zess_git::{
    DiffSide, DiffTarget, IndexIdentity, IndexSnapshot, LineChange, StagedLines, compare_lines,
};
use zess_plugin::{HunkMotion, PreviewArea};
pub(crate) use zess_protocol::workspace_view::SectionSource;
use zess_protocol::{
    resource::{DocumentStage, GitComparison, PagePatch, StagedHunk},
    workspace_view::{DiffFocus, DocumentPane},
};
use zess_text::{RenderResult, TextBuffer, TextEffect};
use zess_ui::{CursorShape, Frame, FrameRow, MouseEvent, MouseKind, ScrollMode, Span, fit};

use crate::documents::{Documents, OptimisticIndex, select_with_mouse};
use crate::presentation::{
    CHANGE_GUTTER_WIDTH, ChangedLine, ChangedLineStyle, HunkMarker, LineNumbers, diff_line_number,
    line_number_text,
};

use super::presentation::{put_row, put_rows};

mod alignment;
mod patch;
mod project;
mod project_hunks;
mod section_diff;
mod selection;
mod words;
pub(super) use patch::PatchProjection;
pub(crate) use project::{CombinedSection, SectionSelection, SectionViewport};
pub(crate) use project_hunks::StageTarget;
pub(crate) use selection::ProjectHunks;
use selection::{DiffSelection, SelectedLines};
#[cfg(test)]
mod tests;

#[derive(Default)]
struct TextHit {
    area: Option<PreviewArea>,
    gutter: usize,
    header_rows: usize,
    positions: Vec<Option<Vec<usize>>>,
    dragging: bool,
}

impl TextHit {
    fn contains(&self, event: &MouseEvent) -> bool {
        self.area
            .is_some_and(|area| area.contains(event.column.into(), event.row.into()))
    }

    fn position(&self, event: &MouseEvent) -> Option<usize> {
        let area = self.area?;
        let row = usize::from(event.row).checked_sub(area.y + self.header_rows)?;
        let column = usize::from(event.column).saturating_sub(area.x + self.gutter);
        self.positions.get(row)?.as_ref()?.get(column).copied()
    }
}

pub(crate) const BASELINE_VIEW: u64 = 0;

#[derive(Clone)]
enum Source {
    Worktree(IndexIdentity),
    WorktreeDeletion(IndexIdentity),
    Staged {
        original_oid: String,
        staged_oid: String,
        patch_revision: Option<u64>,
        hunks: Vec<StagedHunk>,
    },
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Layout {
    #[default]
    Split,
    Unified,
}

struct AlignedChange {
    lines: LineChange,
    display: Range<usize>,
    split: Range<usize>,
}

impl AlignedChange {
    fn project(changes: Vec<LineChange>) -> Vec<Self> {
        let mut removed = 0;
        let mut extra = 0;
        changes
            .into_iter()
            .map(|lines| {
                let start = lines.modified.start + removed;
                removed += lines.original.len();
                let end = lines.modified.end + removed;
                let split_start = lines.modified.start + extra;
                extra += lines.original.len().saturating_sub(lines.modified.len());
                let split_end = lines.modified.end + extra;
                Self {
                    lines,
                    display: start..end,
                    split: split_start..split_end,
                }
            })
            .collect()
    }
}

pub(crate) fn hunk_source(change: &LineChange, prefer_baseline: bool) -> SectionSource {
    if change.modified.is_empty() || prefer_baseline && !change.original.is_empty() {
        SectionSource::Baseline
    } else {
        SectionSource::Current
    }
}

fn destination_hunk<T>(
    lines: impl DoubleEndedIterator<Item = T>,
    motion: HunkMotion,
    count: usize,
) -> Option<T> {
    let remaining = if motion.is_edge() { 1 } else { count };
    if motion.forward() {
        lines.take(remaining).last()
    } else {
        lines.rev().take(remaining).last()
    }
}

fn take_hunk_count(text: &mut TextBuffer, view: u64) -> usize {
    let count = text.view(view).command_count().value().unwrap_or(1);
    text.cancel_pending_command(view);
    count
}

fn select_hunk_line(text: &mut TextBuffer, view: u64, line: usize) {
    let extend = text.view(view).mode() == "select";
    let position = text.line_to_char(line.min(text.line_count().saturating_sub(1)));
    text.select_at(view, position, extend);
}

fn selection_end(text: &TextBuffer, view: u64) -> Option<usize> {
    text.selections(view)
        .into_iter()
        .map(|cursor| cursor.row.max(cursor.anchor_row))
        .max()
}

fn next_stage_hunk(
    changes: &[AlignedChange],
    edge: Option<(SectionSource, usize)>,
    last: usize,
) -> Option<&LineChange> {
    changes.iter().map(|change| &change.lines).find(|change| {
        edge.is_none_or(|(source, line)| {
            let start = match source {
                SectionSource::Baseline => change.original.start,
                SectionSource::Current => change.modified_rows(last).start,
            };
            start > line
        })
    })
}

fn select_patch_hunk(pane: DocumentPane, line: usize, documents: &mut Documents) {
    documents
        .edit(pane.buffer_id, pane.view_id, |text| {
            if text.view(pane.view_id).mode() == "select" {
                text.set_text_mode(pane.view_id, zess_text::TextMode::Normal)
                    .expect("normal mode is available on both sides of a Git comparison");
            }
            select_hunk_line(text, pane.view_id, line);
            Ok(TextEffect::default())
        })
        .expect("the patch destination belongs to a loaded document");
}

// Character offsets can shift when the preceding lines change in a replacement snapshot.
pub(crate) struct SnapshotSelection {
    cursors: Vec<zess_text::Cursor>,
    primary: usize,
    mode: zess_text::TextMode,
}

impl SnapshotSelection {
    pub(crate) fn capture(text: &TextBuffer, view: u64) -> Self {
        Self {
            cursors: text.selections(view),
            primary: text.view(view).selection().primary_index(),
            mode: text.view(view).text_mode(),
        }
    }

    pub(crate) fn restore(self, text: &mut TextBuffer, view: u64) {
        if matches!(
            self.mode,
            zess_text::TextMode::Normal | zess_text::TextMode::Select
        ) && text.view(view).text_mode() != self.mode
        {
            text.set_text_mode(view, self.mode)
                .expect("normal and select modes are available on both sides of a comparison");
        }
        text.set_selections(view, &self.cursors, self.primary);
    }
}

pub(crate) fn has_explicit_selection(text: &TextBuffer, view: u64) -> bool {
    let cursors = text.selections(view);
    !cursors.is_empty() && cursor_line(text, view, &cursors).is_none()
}

fn cursor_line(text: &TextBuffer, view: u64, cursors: &[zess_text::Cursor]) -> Option<usize> {
    let [cursor] = cursors else {
        return None;
    };
    (text.view(view).mode() != "select"
        && (cursor.row, cursor.column) == (cursor.anchor_row, cursor.anchor_column))
        .then_some(cursor.row)
}

fn selected_source_lines(text: &TextBuffer, view: u64) -> SelectedLines {
    let view_state = text.view(view);
    if view_state.mode() != "select" {
        return SelectedLines::Cursor(view_state.cursor().0);
    }
    SelectedLines::Ranges(
        text.selections(view)
            .into_iter()
            .map(|cursor| cursor.row.min(cursor.anchor_row)..=cursor.row.max(cursor.anchor_row))
            .collect(),
    )
}

pub(crate) fn stage_worktree_changes(
    pane: DocumentPane,
    path: &str,
    index: &IndexIdentity,
    baseline: String,
    documents: &mut Documents,
    changes: Vec<LineChange>,
) -> Result<()> {
    documents.stage(
        pane,
        path,
        DocumentStage {
            index: index.clone(),
            changes,
        },
        baseline,
    )
}

pub(crate) fn restore_worktree_changes(
    pane: DocumentPane,
    documents: &mut Documents,
    baseline: &str,
    changes: &[LineChange],
) -> Result<()> {
    ensure!(
        !documents.is_staging(pane.buffer_id),
        "wait for Git to finish staging this file"
    );
    ensure!(
        !documents.is_reloading(pane.buffer_id),
        "wait for the document to reload"
    );
    let original = baseline.split_inclusive('\n').collect::<Vec<_>>();
    let ending = if baseline.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut replacements: Vec<(Range<usize>, String)> = Vec::new();
    for change in changes {
        let replacement = original[change.original.clone()].concat();
        if let Some((rows, value)) = replacements.last_mut()
            && rows.end == change.modified.start
        {
            rows.end = change.modified.end;
            value.push_str(&replacement);
        } else {
            replacements.push((change.modified.clone(), replacement));
        }
    }
    documents.edit(pane.buffer_id, pane.view_id, |text| {
        if let Some((rows, replacement)) = replacements.last_mut()
            && !replacement.is_empty()
        {
            let length = text.rope().len_chars();
            if !replacement.ends_with('\n') && text.line_to_char(rows.end) < length {
                replacement.push_str(ending);
            }
            if rows.start > 0
                && text.line_to_char(rows.start) == length
                && text.rope().get_char(length.saturating_sub(1)) != Some('\n')
            {
                replacement.insert_str(0, ending);
            }
        }
        text.replace_line_ranges(pane.view_id, replacements.into_iter())
    })?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ComparedDocument {
    version: u64,
    lines: usize,
}

impl ComparedDocument {
    fn new(document: &TextBuffer) -> Self {
        Self {
            version: document.version(),
            lines: document.line_count(),
        }
    }
}

#[derive(Default)]
struct ComparisonWork {
    completed: Option<(ComparedDocument, Rc<[AlignedChange]>)>,
    previous: Option<(ComparedDocument, Rc<[AlignedChange]>, Arc<IndexSnapshot>)>,
    running: Option<mpsc::Receiver<(ComparedDocument, Vec<AlignedChange>)>>,
}

impl ComparisonWork {
    fn visible<'a>(
        &'a self,
        lines: usize,
        staged: Option<&'a StagedLines>,
    ) -> Option<(&'a [AlignedChange], Option<&'a StagedLines>)> {
        let (compared, changes, staged) = if let Some((compared, changes)) = &self.completed {
            (compared, changes, staged)
        } else {
            let (compared, changes, baseline) = self.previous.as_ref()?;
            (compared, changes, baseline.staged.as_ref())
        };
        (compared.lines == lines).then_some((changes, staged))
    }
}

fn changed_line<T>(
    changes: &[T],
    last: usize,
    line: usize,
    ranges: impl Fn(&T) -> &LineChange,
) -> Option<ChangedLine> {
    let i = changes.partition_point(|change| ranges(change).modified_rows(last).end <= line);
    let change = ranges(changes.get(i)?);
    if !change.modified_rows(last).contains(&line) {
        return None;
    }
    if change.modified.is_empty() {
        Some(ChangedLine::Deleted)
    } else {
        Some(ChangedLine::Added)
    }
}

#[derive(Clone, Default)]
pub(crate) struct ComparisonLines(Rc<RefCell<ComparisonWork>>);

impl ComparisonLines {
    pub(crate) fn replacing(previous: &Self, baseline: Arc<IndexSnapshot>) -> Self {
        let work = previous.0.borrow();
        let previous = match &work.completed {
            Some((document, changes)) => Some((*document, changes.clone(), baseline)),
            None => work.previous.clone(),
        };
        Self(Rc::new(RefCell::new(ComparisonWork {
            previous,
            ..ComparisonWork::default()
        })))
    }

    pub(crate) fn set_changes(&self, document: &TextBuffer, changes: Vec<LineChange>) {
        self.0.borrow_mut().completed = Some((
            ComparedDocument::new(document),
            AlignedChange::project(changes).into(),
        ));
    }

    pub(crate) fn ready(&self, document: &TextBuffer) -> bool {
        self.completed(document.version()).is_some()
    }

    pub(crate) fn poll(
        &self,
        modified: &TextBuffer,
        original: impl FnOnce() -> String + Send + 'static,
    ) -> bool {
        let mut work = self.0.borrow_mut();
        let mut completed = false;
        if let Some(receiver) = &work.running {
            match receiver.try_recv() {
                Ok((version, changes)) => {
                    work.running = None;
                    work.previous = None;
                    work.completed = Some((version, changes.into()));
                    completed = true;
                }
                Err(mpsc::TryRecvError::Empty) => return false,
                Err(mpsc::TryRecvError::Disconnected) => work.running = None,
            }
        }
        let compared = ComparedDocument::new(modified);
        if work
            .completed
            .as_ref()
            .is_none_or(|(done, _)| *done != compared)
        {
            let modified = modified.rope().clone();
            let (send, receive) = mpsc::channel();
            work.running = Some(receive);
            thread::spawn(move || {
                let changes = compare_lines(&original(), &modified.to_string());
                let _ = send.send((compared, AlignedChange::project(changes)));
            });
        }
        completed
    }

    fn completed(&self, version: u64) -> Option<Ref<'_, Rc<[AlignedChange]>>> {
        Ref::filter_map(self.0.borrow(), |work| {
            let (compared, changes) = work.completed.as_ref()?;
            (compared.version == version).then_some(changes)
        })
        .ok()
    }

    pub(crate) fn line_mark(&self, lines: usize, line: usize) -> Option<ChangedLine> {
        let work = self.0.borrow();
        let (changes, _) = work.visible(lines, None)?;
        changed_line(changes, lines.saturating_sub(1), line, |change| {
            &change.lines
        })
    }

    pub(crate) fn file_gutter_mark(
        &self,
        lines: usize,
        line: usize,
        staged: Option<&StagedLines>,
    ) -> Option<ChangedLineStyle> {
        let work = self.0.borrow();
        let (changes, staged) = work.visible(lines, staged)?;
        if let Some(change) = changed_line(changes, lines.saturating_sub(1), line, |change| {
            &change.lines
        }) {
            return Some(change.with_marker(Some(HunkMarker::Unstaged)));
        }

        let staged = staged.filter(|staged| !staged.changes.is_empty())?;
        let row = corresponding_line(changes, SectionSource::Current, line);
        let change = changed_line(&staged.changes, staged.last_row, row, |change| change)?;
        Some(change.with_marker(Some(HunkMarker::Staged)))
    }

    fn worktree_hunk(
        &self,
        pane: DocumentPane,
        documents: &Documents,
    ) -> Result<Ref<'_, LineChange>, &'static str> {
        let (line, _) = documents
            .position(pane.buffer_id, pane.view_id)
            .ok_or("document view has not loaded")?;
        self.worktree_hunk_at(pane, SectionSource::Current, line, documents)
    }

    fn worktree_hunk_at(
        &self,
        pane: DocumentPane,
        source: SectionSource,
        line: usize,
        documents: &Documents,
    ) -> Result<Ref<'_, LineChange>, &'static str> {
        let text = documents
            .text(pane.buffer_id)
            .ok_or("document has not loaded")?;
        let changes = self
            .completed(text.version())
            .ok_or("wait for the Git comparison to finish")?;
        let last = text.line_count().saturating_sub(1);
        Ref::filter_map(changes, |changes| {
            changes
                .iter()
                .map(|change| &change.lines)
                .find(|change| match source {
                    SectionSource::Baseline => change.original.contains(&line),
                    SectionSource::Current => change.modified_rows(last).contains(&line),
                })
        })
        .map_err(|_| "move the cursor onto a Git hunk")
    }

    pub(crate) fn has_worktree_hunk(&self, pane: DocumentPane, documents: &Documents) -> bool {
        self.worktree_hunk(pane, documents).is_ok()
    }

    pub(crate) fn has_selected_changes(&self, pane: DocumentPane, documents: &Documents) -> bool {
        let Some(text) = documents.text(pane.buffer_id) else {
            return false;
        };
        let Some(changes) = self.completed(text.version()) else {
            return false;
        };
        let lines = selected_source_lines(text, pane.view_id);
        changes
            .iter()
            .any(|change| lines.intersects(&change.lines.modified))
    }

    pub(crate) fn selected_changes(
        &self,
        pane: DocumentPane,
        baseline: &str,
        documents: &Documents,
    ) -> Result<Vec<LineChange>> {
        let document = documents
            .text(pane.buffer_id)
            .context("document has not loaded")?;
        let changes = self
            .completed(document.version())
            .context("wait for the Git comparison to finish")?;
        let selection = DiffSelection::current(selected_source_lines(document, pane.view_id));
        let split = section_diff::SectionDiff::split_changes(
            &TextBuffer::new(baseline),
            document,
            &changes,
        );
        let selected = selection.changes(&split);
        ensure!(
            !selected.is_empty(),
            "select modified lines to stage or restore"
        );
        Ok(selected)
    }

    pub(crate) fn stage_hunk(
        &self,
        pane: DocumentPane,
        path: &str,
        baseline: &IndexSnapshot,
        documents: &mut Documents,
    ) -> Result<()> {
        let change = self
            .worktree_hunk(pane, documents)
            .map_err(anyhow::Error::msg)?;
        stage_worktree_changes(
            pane,
            path,
            &baseline.index,
            baseline.text.clone(),
            documents,
            vec![(*change).clone()],
        )
    }

    pub(crate) fn restore_hunk(
        &self,
        pane: DocumentPane,
        index: &str,
        documents: &mut Documents,
    ) -> Result<()> {
        let change = self
            .worktree_hunk(pane, documents)
            .map_err(anyhow::Error::msg)?;
        restore_worktree_changes(pane, documents, index, std::slice::from_ref(&*change))
    }

    pub(crate) fn advance_worktree_hunk(&self, pane: DocumentPane, documents: &mut Documents) {
        let Some(text) = documents.text(pane.buffer_id) else {
            return;
        };
        let Some(changes) = self.completed(text.version()) else {
            return;
        };
        let last = text.line_count().saturating_sub(1);
        let edge = selection_end(text, pane.view_id).map(|line| (SectionSource::Current, line));
        if let Some(change) = next_stage_hunk(&changes, edge, last) {
            select_patch_hunk(pane, change.modified.start.min(last), documents);
            documents
                .text_mut(pane.buffer_id)
                .expect("the selected hunk belongs to the loaded document")
                .reveal_jump(pane.view_id);
        }
    }

    pub(crate) fn move_worktree_hunk(
        &self,
        pane: DocumentPane,
        motion: HunkMotion,
        documents: &mut Documents,
    ) -> Result<()> {
        documents.edit(pane.buffer_id, pane.view_id, |text| {
            let count = take_hunk_count(text, pane.view_id);
            let changes = self
                .completed(text.version())
                .context("wait for the Git comparison to finish")?;
            let cursor = text.view(pane.view_id).cursor().0;
            let last = text.line_count().saturating_sub(1);
            let rows = changes.iter().filter_map(|change| {
                let rows = &change.lines.modified;
                let line = rows.start.min(last);
                let eligible = motion.is_edge()
                    || if motion.forward() {
                        line > cursor
                    } else {
                        line < cursor && rows.end <= cursor
                    };
                eligible.then_some(line)
            });
            if let Some(line) = destination_hunk(rows, motion, count) {
                select_hunk_line(text, pane.view_id, line);
            }
            Ok(TextEffect::default())
        })?;
        Ok(())
    }
}

enum UnifiedRow {
    Removed(usize),
    Current {
        line: usize,
        original: Option<usize>,
    },
}

impl UnifiedRow {
    fn at(changes: &[AlignedChange], row: usize) -> Self {
        let next = changes.partition_point(|change| change.display.end <= row);
        if let Some(change) = changes.get(next)
            && change.display.contains(&row)
        {
            let offset = row - change.display.start;
            if offset < change.lines.original.len() {
                return Self::Removed(change.lines.original.start + offset);
            }
            let current_offset = offset - change.lines.original.len();
            return Self::Current {
                line: change.lines.modified.start + current_offset,
                original: None,
            };
        }
        let (original, current, end) = next.checked_sub(1).map_or((0, 0, 0), |i| {
            let change = &changes[i];
            (
                change.lines.original.end,
                change.lines.modified.end,
                change.display.end,
            )
        });
        let offset = row - end;
        Self::Current {
            line: current + offset,
            original: Some(original + offset),
        }
    }

    const fn original(&self) -> Option<usize> {
        match self {
            Self::Removed(line) => Some(*line),
            Self::Current { original, .. } => *original,
        }
    }

    const fn current(&self) -> Option<usize> {
        match self {
            Self::Removed(_) => None,
            Self::Current { line, .. } => Some(*line),
        }
    }
}

fn display_row(changes: &[AlignedChange], line: usize, baseline: bool) -> usize {
    let source_range = |change: &AlignedChange| {
        if baseline {
            change.lines.original.clone()
        } else {
            change.lines.modified.clone()
        }
    };
    let next = changes.partition_point(|change| source_range(change).end <= line);
    if let Some(change) = changes.get(next)
        && source_range(change).contains(&line)
    {
        let start = if baseline {
            change.display.start
        } else {
            change.display.start + change.lines.original.len()
        };
        let offset = line - source_range(change).start;
        return start + offset;
    }
    next.checked_sub(1).map_or(line, |i| {
        let change = &changes[i];
        let offset = line - source_range(change).end;
        change.display.end + offset
    })
}

#[derive(Default)]
struct UnifiedViewport {
    scroll: usize,
    line_count: usize,
    top_line: Option<SourcePosition>,
    rows: Vec<Option<UnifiedRow>>,
}

impl UnifiedViewport {
    fn layout(
        &mut self,
        changes: &[AlignedChange],
        baseline_lines: usize,
        current_lines: usize,
        height: usize,
        (baseline, view): (bool, &zess_text::TextView),
        reveal: Option<Range<usize>>,
    ) {
        let cursor_row = display_row(changes, view.cursor().0, baseline);
        self.line_count = current_lines
            + changes
                .last()
                .map_or(0, |change| change.display.end - change.lines.modified.end);

        if let Some(SourcePosition { source, line, .. }) = self.top_line {
            let baseline = source == SectionSource::Baseline;
            let lines = if baseline {
                baseline_lines
            } else {
                current_lines
            };
            self.scroll = display_row(changes, line.min(lines.saturating_sub(1)), baseline);
        }
        let reveal = reveal.or_else(|| view.jump_pending().then_some(cursor_row..cursor_row + 1));
        if let Some(rows) = reveal {
            let offset = zess_ui::jump_cursor_offset(
                height,
                rows.len(),
                cursor_row.saturating_sub(rows.start),
            );
            self.scroll = cursor_row.saturating_sub(offset);
            self.top_line = None;
        }
        if view.scroll_mode() == ScrollMode::FollowSelection {
            if cursor_row < self.scroll {
                self.scroll = cursor_row;
                self.top_line = None;
            } else if cursor_row >= self.scroll + height.max(1) {
                self.scroll = cursor_row + 1 - height.max(1);
                self.top_line = None;
            }
        } else {
            self.scroll = self.scroll.min(self.line_count.saturating_sub(1));
        }
        self.rows = (self.scroll..(self.scroll + height).min(self.line_count))
            .map(|row| Some(UnifiedRow::at(changes, row)))
            .collect();
        if self.top_line.is_none()
            && let Some(row) = self.rows.first().and_then(Option::as_ref)
        {
            self.top_line = row
                .original()
                .filter(|&line| line < baseline_lines)
                .map(|line| SourcePosition::line(SectionSource::Baseline, line))
                .or_else(|| {
                    row.current()
                        .map(|line| SourcePosition::line(SectionSource::Current, line))
                });
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct SourcePosition {
    pub(crate) source: SectionSource,
    pub(crate) line: usize,
    // Character offset within the line, independent of wrapping width.
    offset: usize,
}

impl SourcePosition {
    pub(crate) const fn line(source: SectionSource, line: usize) -> Self {
        Self {
            source,
            line,
            offset: 0,
        }
    }
}

#[derive(PartialEq)]
pub(crate) enum ViewportAnchor {
    Fixed(SourcePosition),
    Current {
        buffer: u64,
        position: zess_text::TrackedSelection,
    },
}

impl ViewportAnchor {
    pub(crate) fn resolve(&self, documents: &Documents) -> Option<SourcePosition> {
        match self {
            Self::Fixed(point) => Some(*point),
            Self::Current { buffer, position } => {
                let text = documents.text(*buffer)?;
                let start = position
                    .selection()
                    .primary()
                    .from()
                    .min(text.rope().len_chars());
                let line = text.rope().char_to_line(start);
                Some(SourcePosition {
                    source: SectionSource::Current,
                    line,
                    offset: start - text.line_to_char(line),
                })
            }
        }
    }
}

#[derive(PartialEq)]
pub(crate) struct FileViewport {
    pub(crate) layout: Layout,
    split: SplitScroll<ViewportAnchor>,
    unified: Option<UnifiedPosition>,
}

#[derive(PartialEq)]
struct UnifiedPosition {
    scroll: usize,
    top_line: Option<ViewportAnchor>,
}

#[derive(Clone, Copy, Default, PartialEq)]
struct SplitScroll<T = usize> {
    baseline: usize,
    current: T,
    aligned_on_hunk: bool,
}

impl SplitScroll {
    fn other_top(&mut self, changes: &[AlignedChange], source: SectionSource, top: usize) -> usize {
        let (focused, other) = match source {
            SectionSource::Baseline => (self.baseline, self.current),
            SectionSource::Current => (self.current, self.baseline),
        };
        // An earlier insertion or deletion can put the two top rows outside
        // the common context. Keep the two origins until the user scrolls.
        if self.aligned_on_hunk && top == focused {
            return other;
        }
        self.aligned_on_hunk = false;
        corresponding_line(changes, source, top)
    }
}

enum HunkNavigation {
    AwaitingStage(StageTarget),
    AppliedStage(StageTarget),
    Reveal(SectionSource, usize),
}

struct DisplaySources<'a> {
    index: &'a mut TextBuffer,
    current: Option<&'a mut TextBuffer>,
    changes: &'a [AlignedChange],
}

struct PublishedDocument {
    compared: ComparedDocument,
    displayed: TextBuffer,
}

struct PublishedDiff {
    index: TextBuffer,
    current: Option<Box<PublishedDocument>>,
    changes: Rc<[AlignedChange]>,
    combined: Option<project_hunks::CombinedChanges>,
    section_diff: Option<Rc<section_diff::SectionDiff>>,
}

impl PublishedDiff {
    fn split_changes(&self) -> &[AlignedChange] {
        self.section_diff
            .as_ref()
            .map_or(&self.changes, |diff| &diff.split)
    }

    fn matches(&self, text: &TextBuffer) -> bool {
        self.current
            .as_ref()
            .is_some_and(|snapshot| snapshot.compared == ComparedDocument::new(text))
    }

    fn publish(&mut self, document: &TextBuffer, view: u64, changes: Rc<[AlignedChange]>) {
        self.current = Some(Box::new(PublishedDocument {
            compared: ComparedDocument::new(document),
            displayed: document.readonly_snapshot(view),
        }));
        self.changes = changes;
        self.combined = None;
        self.section_diff = None;
    }

    fn retained_text(&self, pane: DocumentPane, documents: &Documents) -> Option<&TextBuffer> {
        let current = self.current.as_ref()?;
        if documents
            .text(pane.buffer_id)
            .is_some_and(|live| live.preserves_lines_since(current.compared.version))
        {
            None
        } else {
            Some(&current.displayed)
        }
    }

    fn display_sources<'a>(
        &'a mut self,
        pane: DocumentPane,
        documents: &'a mut Documents,
    ) -> DisplaySources<'a> {
        let changes = if self.current.is_some() {
            &self.changes[..]
        } else {
            &[]
        };
        let current = if self.retained_text(pane, documents).is_some() {
            self.current.as_mut().map(|current| &mut current.displayed)
        } else {
            documents.text_for_view(pane)
        };
        DisplaySources {
            index: &mut self.index,
            current,
            changes,
        }
    }

    fn remember_view(&mut self, pane: DocumentPane, documents: &Documents) {
        if let Some(snapshot) = self.current.as_mut()
            && let Some(live) = documents.text(pane.buffer_id)
            && live.preserves_lines_since(snapshot.compared.version)
        {
            snapshot
                .displayed
                .refresh_render_snapshot(live, pane.view_id);
        }
    }
}

pub(crate) struct Editor {
    pub(crate) pane: DocumentPane,
    target: DiffTarget,
    source: Source,
    layout: Layout,
    published: PublishedDiff,
    focus: DiffFocus,
    baseline_hit: TextHit,
    worktree: TextHit,
    unified: Option<UnifiedViewport>,
    split_scroll: SplitScroll,
    navigation: Option<HunkNavigation>,
    filtered_head: Option<Box<zess_git::FilteredHead>>,
    head_comparison: RefCell<Option<(Arc<String>, ComparisonLines)>>,
    section_folds: project::SectionFolds,
    comparison_lines: ComparisonLines,
    pending_baseline: Option<(Arc<String>, ComparisonLines)>,
    pub(super) awaiting_baseline: bool,
    optimistic: Option<(Rc<OptimisticIndex>, ComparisonLines)>,
}

fn span(text: impl Into<String>, style: &str) -> Span {
    Span {
        text: text.into(),
        style: style.into(),
        base_style: None,
    }
}

pub(crate) fn header(title: &str, width: usize) -> FrameRow {
    FrameRow {
        spans: vec![span(fit(title, width), "status.diff")],
    }
}

fn status_row(text: &str, width: usize) -> FrameRow {
    FrameRow {
        spans: vec![span(fit(text, width), "status")],
    }
}

fn prepend_gutter(
    row: &mut FrameRow,
    number: Option<usize>,
    gutter: usize,
    change: Option<ChangedLine>,
    hunk: Option<HunkMarker>,
) {
    if gutter == 0 {
        return;
    }
    let digits = gutter - CHANGE_GUTTER_WIDTH - 1;
    let style = change.map(|line| line.with_marker(hunk));
    let gap = diff_line_number(" ".into(), style);
    let marker = match (hunk, change) {
        (Some(hunk), _) => hunk.gutter(change),
        (None, Some(_)) => HunkMarker::Unstaged.gutter(change),
        (None, None) => gap.clone(),
    };
    let number = diff_line_number(
        number.map_or_else(
            || " ".repeat(digits + 1),
            |number| line_number_text(number, digits + 1),
        ),
        style,
    );
    row.spans.splice(..0, [marker, gap, number]);
}

fn render_line(
    row: &mut FrameRow,
    number: Option<usize>,
    width: usize,
    gutter: usize,
    change: Option<ChangedLine>,
    hunk: Option<HunkMarker>,
) {
    if let Some(change) = change {
        change
            .with_marker(hunk)
            .paint(&mut row.spans, width - gutter);
    }
    prepend_gutter(row, number, gutter, change, hunk);
}

fn gutter_width(lines: usize, width: usize) -> usize {
    let gutter = CHANGE_GUTTER_WIDTH + lines.to_string().len() + 1;
    if gutter < width { gutter } else { 0 }
}

enum SplitTarget {
    Line(usize),
    Insertion(usize),
}

impl SplitTarget {
    fn cursor_line(self, target: &TextBuffer) -> usize {
        let (Self::Line(line) | Self::Insertion(line)) = self;
        line.min(target.line_count() - 1)
    }
}

fn corresponding_line(changes: &[AlignedChange], source: SectionSource, line: usize) -> usize {
    let i = changes.partition_point(|change| {
        let (from, _) = source.comparison_ranges(&change.lines);
        from.end < line || (!from.is_empty() && from.end == line)
    });
    if let Some(change) = changes.get(i) {
        let (from, to) = source.comparison_ranges(&change.lines);
        if from.contains(&line) || from.start == line {
            return to.start + (line - from.start).min(to.len().saturating_sub(1));
        }
    }
    i.checked_sub(1).map_or(line, |i| {
        let (from, to) = source.comparison_ranges(&changes[i].lines);
        let offset = line - from.end;
        to.end + offset
    })
}

fn visible_source_lines(mut lines: impl DoubleEndedIterator<Item = usize>) -> Range<usize> {
    let Some(first) = lines.next() else {
        return 0..0;
    };
    first..lines.next_back().unwrap_or(first) + 1
}

fn rendered_row(render: &mut RenderResult, line: Option<usize>) -> Option<(FrameRow, Vec<usize>)> {
    let row = line?.checked_sub(render.scroll)?;
    Some((
        std::mem::take(render.rows.get_mut(row)?),
        std::mem::take(render.hit_positions.get_mut(row)?),
    ))
}

fn projected_cursor(
    render: &RenderResult,
    area: PreviewArea,
    gutter: usize,
    rows: &[Option<UnifiedRow>],
    source: fn(&UnifiedRow) -> Option<usize>,
) -> Option<(u16, u16)> {
    let (x, y) = render.cursor?;
    let line = render.scroll + usize::from(y);
    let row = rows
        .iter()
        .position(|row| row.as_ref().and_then(source) == Some(line))?;
    Some((
        u16::try_from(area.x + gutter + usize::from(x)).ok()?,
        u16::try_from(area.y + row + 1).ok()?,
    ))
}

impl Editor {
    fn new_comparison(
        pane: DocumentPane,
        target: DiffTarget,
        source: Source,
        baseline: &str,
    ) -> Self {
        let path = match &source {
            Source::Worktree(index) | Source::WorktreeDeletion(index) => {
                index.rename_from().unwrap_or(&target.path)
            }
            Source::Staged { .. } => target.original_path.as_deref().unwrap_or(&target.path),
        };
        let mut index = TextBuffer::new_remote_preview(baseline, Path::new(path));
        index.set_readonly(true);
        index.ensure_view(BASELINE_VIEW);
        let baseline_focused = matches!(source, Source::WorktreeDeletion(_));
        Self {
            pane,
            target,
            source,
            layout: Layout::default(),
            published: PublishedDiff {
                index,
                current: None,
                changes: Rc::default(),
                combined: None,
                section_diff: None,
            },
            focus: DiffFocus::from_baseline(baseline_focused),
            baseline_hit: TextHit::default(),
            worktree: TextHit::default(),
            unified: None,
            split_scroll: SplitScroll::default(),
            navigation: None,
            filtered_head: None,
            head_comparison: RefCell::default(),
            section_folds: project::SectionFolds::default(),
            comparison_lines: ComparisonLines::default(),
            pending_baseline: None,
            awaiting_baseline: false,
            optimistic: None,
        }
    }

    pub(crate) fn comparison(pane: DocumentPane, mut comparison: GitComparison) -> Self {
        let filtered_head = match &mut comparison {
            GitComparison::Unstaged { baseline, .. }
            | GitComparison::UnstagedDeletion { baseline, .. } => baseline
                .staged
                .as_mut()
                .and_then(|lines| lines.filtered_head.take()),
            GitComparison::Staged { .. } => None,
        };
        let (target, source, baseline) = match comparison {
            GitComparison::Unstaged { target, baseline } => {
                (target, Source::Worktree(baseline.index), baseline.text)
            }
            GitComparison::UnstagedDeletion { target, baseline } => (
                target,
                Source::WorktreeDeletion(baseline.index),
                baseline.text,
            ),
            GitComparison::Staged {
                target,
                baseline,
                original_oid,
                staged_oid,
                patch_revision,
                hunks,
            } => (
                target,
                Source::Staged {
                    original_oid,
                    staged_oid,
                    patch_revision,
                    hunks,
                },
                baseline,
            ),
        };
        let mut editor = Self::new_comparison(pane, target, source, &baseline);
        editor.filtered_head = filtered_head;
        editor
    }

    pub(crate) const fn target(&self) -> (DiffSide, &DiffTarget) {
        let side = match self.source {
            Source::Worktree(_) | Source::WorktreeDeletion(_) => DiffSide::Unstaged,
            Source::Staged { .. } => DiffSide::Staged,
        };
        (side, &self.target)
    }

    fn staged_marker(&self) -> Option<HunkMarker> {
        matches!(self.source, Source::Staged { .. }).then_some(HunkMarker::Staged)
    }

    pub(crate) fn update_comparison(&mut self, pane: DocumentPane, comparison: GitComparison) {
        let comparison = match comparison {
            GitComparison::Unstaged { target, baseline }
                if self.pane == pane && self.target() == (DiffSide::Unstaged, &target) =>
            {
                self.set_baseline(baseline);
                return;
            }
            GitComparison::Staged {
                target,
                baseline,
                original_oid,
                staged_oid,
                patch_revision,
                hunks,
            } if self.pane == pane
                && self.target() == (DiffSide::Staged, &target)
                && self.published.index.text() == baseline =>
            {
                if !matches!(&self.source, Source::Staged { hunks: previous, .. } if *previous == hunks)
                {
                    self.published.current = None;
                }
                self.source = Source::Staged {
                    original_oid,
                    staged_oid,
                    patch_revision,
                    hunks,
                };
                self.awaiting_baseline = false;
                return;
            }
            comparison => comparison,
        };
        let mut editor = Self::comparison(pane, comparison);
        if self.target() == editor.target() {
            editor.layout = self.layout;
            if !editor.is_worktree_deleted() {
                editor.focus = self.focus;
            }
            editor.unified = self.unified.take();
            editor.split_scroll = self.split_scroll;
            let baseline = editor.published.index.text();
            std::mem::swap(&mut editor.published.index, &mut self.published.index);
            editor.published.index.replace_readonly(&baseline).unwrap();
        }
        *self = editor;
    }

    pub(crate) fn active_baseline(&self) -> Option<&TextBuffer> {
        self.focus.is_baseline().then_some(&self.published.index)
    }

    pub(crate) const fn is_worktree_deleted(&self) -> bool {
        matches!(self.source, Source::WorktreeDeletion(_))
    }

    fn projected_changes(&self, layout: Layout) -> &[AlignedChange] {
        match layout {
            Layout::Split => self.published.split_changes(),
            Layout::Unified => self
                .published
                .section_diff
                .as_ref()
                .map_or(&self.published.changes, |diff| &diff.changes),
        }
    }

    fn split_target(&self, source: SectionSource, line: usize) -> SplitTarget {
        let changes = self.projected_changes(Layout::Split);
        let next = changes
            .partition_point(|change| source.comparison_ranges(&change.lines).0.start <= line);
        let Some(index) = next.checked_sub(1) else {
            return SplitTarget::Line(line);
        };
        let (from, to) = source.comparison_ranges(&changes[index].lines);
        if line >= from.end {
            return SplitTarget::Line(to.end + (line - from.end));
        }
        match to.clone().nth(line - from.start) {
            Some(line) => SplitTarget::Line(line),
            None => SplitTarget::Insertion(to.end),
        }
    }

    pub(crate) fn source_line(&self, documents: &Documents) -> Result<usize> {
        ensure!(!self.is_worktree_deleted(), "Git worktree file is deleted");
        let document = documents
            .text(self.pane.buffer_id)
            .context("wait for the Git comparison to finish")?;
        if self.focus.is_baseline() {
            ensure!(
                self.published.matches(document),
                "wait for the Git comparison to finish"
            );
            let line = self.published.index.view(BASELINE_VIEW).cursor().0;
            return Ok(self
                .split_target(SectionSource::Baseline, line)
                .cursor_line(document));
        }
        documents
            .position(self.pane.buffer_id, self.pane.view_id)
            .map(|(row, _)| row)
            .context("wait for the Git comparison to finish")
    }

    pub(crate) fn active_baseline_mut(&mut self) -> Option<&mut TextBuffer> {
        self.focus
            .is_baseline()
            .then_some(&mut self.published.index)
    }

    pub(crate) fn focused_snapshot_mut(
        &mut self,
        documents: &Documents,
    ) -> Option<(SectionSource, &mut TextBuffer)> {
        if self.focus.is_baseline() {
            return Some((SectionSource::Baseline, &mut self.published.index));
        }
        self.retained_text(documents)?;
        let current = self.published.current.as_mut()?;
        Some((SectionSource::Current, &mut current.displayed))
    }

    pub(crate) const fn focus(&self) -> DiffFocus {
        self.focus
    }

    pub(crate) fn active_view<'a>(
        &'a self,
        documents: &'a Documents,
    ) -> Option<&'a zess_text::TextView> {
        if let Some(text) = self.active_baseline() {
            return Some(text.view(BASELINE_VIEW));
        }
        let DocumentPane { buffer_id, view_id } = self.pane;
        documents.position(buffer_id, view_id)?;
        Some(documents.text(buffer_id)?.view(view_id))
    }

    pub(crate) fn set_scroll_mode(&mut self, documents: &mut Documents, mode: ScrollMode) {
        if let Some(text) = self.active_baseline_mut() {
            text.set_scroll_mode(BASELINE_VIEW, mode);
        } else if let Some(text) = documents.text_for_view(self.pane) {
            text.set_scroll_mode(self.pane.view_id, mode);
        }
    }

    pub(crate) fn focus_side(&mut self, side: SectionSource, documents: &mut Documents) -> bool {
        if self.focus == DiffFocus::SplitDeletion {
            self.focus = DiffFocus::Baseline;
        }
        if self.is_worktree_deleted()
            || self.focus.is_baseline() == (side == SectionSource::Baseline)
        {
            return false;
        }
        self.cancel_hunk_navigation();
        if self.focus.is_baseline() {
            self.published.index.cancel_pending_command(BASELINE_VIEW);
            self.focus = DiffFocus::Current;
            if self.unified.is_none()
                && let Some(area) = self.worktree.area.filter(|area| area.height > 1)
            {
                let pane = self.pane;
                let height = area.height - 1;
                documents.edit_existing_view(pane.buffer_id, pane.view_id, |text| {
                    let row = text.view(pane.view_id).cursor().0;
                    let first = self
                        .split_scroll
                        .current
                        .clamp((row + 1).saturating_sub(height), row);
                    text.set_view_top_line(pane.view_id, first);
                });
            }
        } else if let Some(viewport) = &self.unified {
            let projected = self.projected_changes(Layout::Unified);
            let display_cursor = self
                .cursor_source_line(documents)
                .map_or(viewport.scroll, |(_, line)| {
                    display_row(projected, line, false)
                });
            let aligned = UnifiedRow::at(projected, display_cursor).original();
            let Some(line) = self
                .published
                .changes
                .iter()
                .filter(|change| !change.lines.original.is_empty())
                .map(|change| {
                    aligned
                        .filter(|line| change.lines.original.contains(line))
                        .unwrap_or(change.lines.original.start)
                })
                .min_by_key(|&line| display_row(projected, line, true).abs_diff(display_cursor))
            else {
                return false;
            };
            self.published.index.goto_line(BASELINE_VIEW, line);
            self.focus = DiffFocus::Baseline;
        } else {
            if self
                .baseline_hit
                .area
                .is_none_or(|area| area.height <= self.baseline_hit.header_rows)
            {
                return false;
            }
            let first = self.split_scroll.baseline;
            let rows = self.baseline_hit.positions.len();
            if !(first..first + rows).contains(&self.published.index.view(BASELINE_VIEW).cursor().0)
            {
                self.published.index.goto_line(BASELINE_VIEW, first);
            }
            self.published.index.set_view_top_line(BASELINE_VIEW, first);
            self.focus = DiffFocus::Baseline;
        }
        self.set_scroll_mode(documents, ScrollMode::FollowSelection);
        true
    }

    pub(crate) fn track_viewport_anchor(
        &self,
        documents: &mut Documents,
        point: SourcePosition,
    ) -> ViewportAnchor {
        let buffer = self.pane.buffer_id;
        if point.source == SectionSource::Current
            && let Some(text) = documents.text_mut(buffer)
        {
            let line = point.line.min(text.line_count().saturating_sub(1));
            let start = (text.line_to_char(line) + point.offset).min(text.rope().len_chars());
            return ViewportAnchor::Current {
                buffer,
                position: text.track_selection(zess_text::Selection::point(start)),
            };
        }
        ViewportAnchor::Fixed(point)
    }

    pub(crate) fn file_viewport(&self, documents: &mut Documents) -> FileViewport {
        let current = SourcePosition::line(SectionSource::Current, self.split_scroll.current);
        FileViewport {
            layout: self.layout,
            split: SplitScroll {
                current: self.track_viewport_anchor(documents, current),
                baseline: self.split_scroll.baseline,
                aligned_on_hunk: self.split_scroll.aligned_on_hunk,
            },
            unified: self.unified.as_ref().map(|viewport| UnifiedPosition {
                scroll: viewport.scroll,
                top_line: viewport
                    .top_line
                    .map(|point| self.track_viewport_anchor(documents, point)),
            }),
        }
    }

    pub(crate) fn restore_file_viewport(&mut self, viewport: &FileViewport, documents: &Documents) {
        self.split_scroll = SplitScroll {
            current: viewport
                .split
                .current
                .resolve(documents)
                .map_or(0, |point| point.line),
            baseline: viewport.split.baseline,
            aligned_on_hunk: viewport.split.aligned_on_hunk,
        };
        self.unified = viewport.unified.as_ref().map(|saved| UnifiedViewport {
            scroll: saved.scroll,
            top_line: saved
                .top_line
                .as_ref()
                .and_then(|anchor| anchor.resolve(documents)),
            ..UnifiedViewport::default()
        });
    }

    pub(crate) fn change_layout(&mut self, layout: Option<Layout>) {
        self.layout.set_or_toggle(layout);
    }

    pub(crate) const fn invalidate_baseline(&mut self) {
        self.awaiting_baseline = true;
    }

    pub(crate) const fn baseline_confirmed(&self) -> bool {
        !self.awaiting_baseline && self.pending_baseline.is_none() && self.optimistic.is_none()
    }

    pub(crate) fn set_baseline(&mut self, baseline: IndexSnapshot) {
        if !matches!(self.source, Source::Worktree(_)) {
            return;
        }
        self.awaiting_baseline = false;
        if self.optimistic_index().is_some_and(|stage| {
            stage.expected == baseline.index && *stage.baseline == baseline.text
        }) {
            return;
        }
        self.optimistic = None;
        if self.published.index.rope() == baseline.text.as_str() {
            self.pending_baseline = None;
        } else if self
            .pending_baseline
            .as_ref()
            .is_none_or(|(text, _)| **text != baseline.text)
        {
            self.pending_baseline = Some((Arc::new(baseline.text), ComparisonLines::default()));
        }
        self.filtered_head = baseline.staged.and_then(|lines| lines.filtered_head);
        self.source = Source::Worktree(baseline.index);
    }

    pub(crate) fn share_comparison_lines(&mut self, lines: ComparisonLines) {
        if !matches!(self.source, Source::Worktree(_)) {
            return;
        }
        if let Some((_, original)) = &mut self.optimistic {
            *original = lines;
        } else if let Some((_, pending)) = &mut self.pending_baseline {
            *pending = lines;
        } else {
            self.comparison_lines = lines;
        }
    }

    pub(crate) fn optimistic_index(&self) -> Option<&OptimisticIndex> {
        self.optimistic.as_ref().map(|(index, _)| index.as_ref())
    }

    fn sync_optimistic_index(&mut self, documents: &Documents, document: &TextBuffer) {
        let Source::Worktree(identity) = &self.source else {
            return;
        };
        let predicted = documents
            .optimistic_index(self.pane.buffer_id)
            .filter(|stage| stage.expected == *identity);
        if let Some((previous, _)) = &self.optimistic {
            if predicted.is_some_and(|stage| Rc::ptr_eq(stage, previous)) {
                return;
            }
            let (previous, lines) = self.optimistic.take().unwrap();
            self.pending_baseline = Some((previous.baseline.clone(), lines));
        }
        if let Some(stage) = predicted
            && self.pending_baseline.is_none()
            && self.published.index.rope() == stage.baseline.as_str()
        {
            let text = stage.text.clone();
            stage.lines.poll(document, move || (*text).clone());
            if stage.lines.ready(document) {
                self.optimistic = Some((stage.clone(), self.comparison_lines.clone()));
                self.pending_baseline = Some((stage.text.clone(), stage.lines.clone()));
            }
        }
    }

    pub(crate) fn poll_comparison(&mut self, documents: &Documents) -> bool {
        let syntax_changed = self.published.index.poll_syntax();
        let Some(document) = documents.text(self.pane.buffer_id) else {
            return syntax_changed;
        };
        self.sync_optimistic_index(documents, document);
        let changes = if let Some((baseline, lines)) = &self.pending_baseline {
            let baseline = baseline.clone();
            lines.poll(document, move || (*baseline).clone());
            lines
                .completed(document.version())
                .map(|changes| Rc::clone(&changes))
        } else if let Source::Staged { hunks, .. } = &self.source
            && !hunks.is_empty()
        {
            if self.published.matches(document) {
                return syntax_changed;
            }
            Some(
                AlignedChange::project(hunks.iter().map(|hunk| hunk.change.clone()).collect())
                    .into(),
            )
        } else {
            let index = self.published.index.rope().clone();
            self.comparison_lines
                .poll(document, move || index.to_string());
            if self.published.matches(document) {
                return syntax_changed;
            }
            self.comparison_lines
                .completed(document.version())
                .map(|changes| Rc::clone(&changes))
        };
        let Some(changes) = changes else {
            return syntax_changed;
        };
        if let Some((baseline, lines)) = self.pending_baseline.take() {
            self.published.index.replace_readonly(&baseline).unwrap();
            self.comparison_lines = lines;
        }
        self.split_scroll.aligned_on_hunk = false;
        self.published.publish(document, self.pane.view_id, changes);
        true
    }

    pub(crate) fn has_selection(&self, documents: &Documents) -> bool {
        if self.focus.is_baseline() {
            return has_explicit_selection(&self.published.index, BASELINE_VIEW);
        }
        documents
            .text(self.pane.buffer_id)
            .is_some_and(|text| has_explicit_selection(text, self.pane.view_id))
    }

    pub(crate) fn in_select_mode(&self, documents: &Documents) -> bool {
        if let Some(baseline) = self.active_baseline() {
            return baseline.view(BASELINE_VIEW).mode() == "select";
        }
        documents
            .text(self.pane.buffer_id)
            .is_some_and(|text| text.view(self.pane.view_id).mode() == "select")
    }

    pub(crate) fn selection_side(&self, documents: &Documents) -> Option<DiffSide> {
        let hunks = self.selected_changes(documents).ok()?;
        (!hunks.is_empty()).then_some(self.target().0)
    }

    pub(crate) fn unstage_selection(
        &self,
        documents: &Documents,
    ) -> Result<zess_protocol::resource::ProjectChange> {
        self.selected_changes(documents)?.unstage(self, documents)
    }

    pub(crate) fn worktree_path(&self) -> &str {
        &self.target.path
    }

    pub(crate) fn stage_selected_changes(
        &self,
        documents: &mut Documents,
        changes: Vec<LineChange>,
    ) -> Result<()> {
        let Source::Worktree(index) = &self.source else {
            anyhow::bail!("use the unstage-hunk command in a staged comparison");
        };
        ensure!(
            self.baseline_confirmed() && self.section_layout_ready(documents),
            "wait for the Git comparison to finish"
        );
        stage_worktree_changes(
            self.pane,
            self.worktree_path(),
            index,
            self.published.index.text(),
            documents,
            changes,
        )
    }

    pub(crate) fn cursor_source_line(
        &self,
        documents: &Documents,
    ) -> Result<(SectionSource, usize)> {
        if self.focus.is_baseline() {
            let line = self.published.index.view(BASELINE_VIEW).cursor().0;
            return Ok((SectionSource::Baseline, line));
        }
        if let Some(snapshot) = self.retained_text(documents) {
            return Ok((
                SectionSource::Current,
                snapshot.view(self.pane.view_id).cursor().0,
            ));
        }
        let (line, _) = documents
            .position(self.pane.buffer_id, self.pane.view_id)
            .context("wait for the Git comparison to finish")?;
        Ok((SectionSource::Current, line))
    }

    pub(crate) fn stage_hunk(&mut self, documents: &mut Documents) -> Result<()> {
        let selected = self.in_select_mode(documents);
        let hunks = if selected {
            self.selected_changes(documents)?
        } else {
            let (source, line) = self.cursor_source_line(documents)?;
            let change = self
                .comparison_lines
                .worktree_hunk_at(self.pane, source, line, documents)
                .map_err(anyhow::Error::msg)?;
            ProjectHunks::for_side(vec![(*change).clone()], DiffSide::Unstaged)
        };
        let layout = if self.unified.is_some() {
            Layout::Unified
        } else {
            Layout::Split
        };
        let target = self
            .patch_selection_end(documents)
            .and_then(|edge| self.stage_target(layout, edge, &hunks));
        hunks.stage(self, documents)?;
        self.navigation = target.map(HunkNavigation::AwaitingStage);
        if selected {
            self.clear_patch_selection(documents);
        }
        Ok(())
    }

    pub(crate) fn restore_hunk_at(
        &self,
        source: SectionSource,
        line: usize,
        documents: &mut Documents,
    ) -> Result<()> {
        ensure!(
            matches!(self.source, Source::Worktree(_)),
            "open an unstaged comparison to restore a hunk"
        );
        ensure!(
            self.section_layout_ready(documents) && self.baseline_confirmed(),
            "wait for the Git comparison to finish"
        );
        let change = self
            .comparison_lines
            .worktree_hunk_at(self.pane, source, line, documents)
            .map_err(anyhow::Error::msg)?;
        self.restore_change(&change, documents)
    }

    fn restore_change(&self, change: &LineChange, documents: &mut Documents) -> Result<()> {
        restore_worktree_changes(
            self.pane,
            documents,
            &self.published.index.text(),
            std::slice::from_ref(change),
        )
    }

    pub(crate) fn restore_hunk(&mut self, documents: &mut Documents) -> Result<()> {
        let (source, line) = self.cursor_source_line(documents)?;
        self.restore_hunk_at(source, line, documents)?;
        self.focus = DiffFocus::Current;
        Ok(())
    }

    pub(crate) fn deleted_file_hunk(&self) -> Result<(&str, &IndexIdentity)> {
        let Source::WorktreeDeletion(index) = &self.source else {
            anyhow::bail!("open a deletion comparison to stage a deleted file");
        };
        ensure!(
            self.published
                .index
                .line_to_char(self.published.index.view(BASELINE_VIEW).cursor().0)
                < self.published.index.rope().len_chars(),
            "move the cursor onto the deleted file"
        );
        Ok((&self.target.path, index))
    }

    pub(crate) fn covers_staged_hunks(&self, patch: &PagePatch) -> Option<bool> {
        let Source::Staged {
            patch_revision,
            hunks,
            ..
        } = &self.source
        else {
            return None;
        };
        if *patch_revision != Some(patch.revision) || self.target != patch.target {
            return None;
        }
        Some(hunks.iter().all(|hunk| patch.rows.contains(&hunk.rows)))
    }

    fn staged_hunk_at(
        &self,
        source: SectionSource,
        line: usize,
        documents: &Documents,
    ) -> Result<(u64, &StagedHunk), &'static str> {
        let Source::Staged {
            patch_revision,
            hunks,
            ..
        } = &self.source
        else {
            return Err("open a staged comparison to unstage a hunk");
        };
        let revision = patch_revision.ok_or("No staged text hunks to unstage")?;
        let last = documents
            .line_count(self.pane.buffer_id)
            .ok_or("wait for the Git comparison to finish")?
            .saturating_sub(1);
        let hunk = hunks
            .iter()
            .find(|hunk| match source {
                SectionSource::Baseline => hunk.change.original.contains(&line),
                SectionSource::Current => hunk.change.modified_rows(last).contains(&line),
            })
            .ok_or("move the cursor onto a staged hunk")?;
        Ok((revision, hunk))
    }

    pub(crate) fn has_staged_hunk_at(
        &self,
        source: SectionSource,
        line: usize,
        documents: &Documents,
    ) -> bool {
        self.staged_hunk_at(source, line, documents).is_ok()
    }

    pub(crate) fn staged_hunk_patch_at(
        &self,
        source: SectionSource,
        line: usize,
        documents: &Documents,
    ) -> Result<PagePatch> {
        let (revision, hunk) = self
            .staged_hunk_at(source, line, documents)
            .map_err(anyhow::Error::msg)?;
        Ok(PagePatch {
            revision,
            side: DiffSide::Staged,
            target: self.target.clone(),
            rows: vec![hunk.rows.clone()],
        })
    }

    pub(crate) fn staged_hunk_patch(&self, documents: &Documents) -> Result<PagePatch> {
        let (source, line) = self.cursor_source_line(documents)?;
        self.staged_hunk_patch_at(source, line, documents)
    }

    pub(crate) fn cursor_hunk_side(&self, documents: &Documents) -> Option<DiffSide> {
        if self.pending_baseline.is_some() {
            return None;
        }
        let (source, line) = self.cursor_source_line(documents).ok()?;
        match self.source {
            Source::Worktree(_) => self
                .comparison_lines
                .worktree_hunk_at(self.pane, source, line, documents)
                .ok()
                .map(|_| DiffSide::Unstaged),
            Source::WorktreeDeletion(_) => {
                self.deleted_file_hunk().ok().map(|_| DiffSide::Unstaged)
            }
            Source::Staged { .. } => self
                .has_staged_hunk_at(source, line, documents)
                .then_some(DiffSide::Staged),
        }
    }

    pub(crate) fn take_hunk_count(&mut self, documents: &mut Documents) -> usize {
        if self.focus.is_baseline() {
            take_hunk_count(&mut self.published.index, BASELINE_VIEW)
        } else {
            let pane = self.pane;
            documents
                .edit_existing_view(pane.buffer_id, pane.view_id, |text| {
                    take_hunk_count(text, pane.view_id)
                })
                .unwrap_or(1)
        }
    }

    pub(crate) fn project_hunks(
        &self,
    ) -> impl DoubleEndedIterator<Item = &LineChange> + ExactSizeIterator {
        self.published.changes.iter().map(|change| &change.lines)
    }

    pub(crate) fn patch_selection_end(
        &self,
        documents: &Documents,
    ) -> Option<(SectionSource, usize)> {
        if !self.in_select_mode(documents) {
            let (source, line) = self.cursor_source_line(documents).ok()?;
            let last = self
                .project_hunks()
                .map(|change| source.comparison_ranges(change).0)
                .find(|rows| rows.contains(&line))
                .map_or(line, |rows| rows.end - 1);
            return Some((source, last));
        }
        let (source, text, view) = if self.focus.is_baseline() {
            (
                SectionSource::Baseline,
                &self.published.index,
                BASELINE_VIEW,
            )
        } else {
            (
                SectionSource::Current,
                documents.text(self.pane.buffer_id)?,
                self.pane.view_id,
            )
        };
        Some((source, selection_end(text, view)?))
    }

    pub(crate) fn clear_patch_selection(&mut self, documents: &mut Documents) {
        if let Some((source, offset)) = self.section_point(documents) {
            self.set_section_selection(
                documents,
                source,
                offset,
                offset,
                zess_text::TextMode::Normal,
            );
        }
    }

    pub(crate) fn cancel_hunk_navigation(&mut self) {
        self.navigation = None;
    }

    pub(crate) fn advance_stage(&mut self) {
        // The receipt precedes the Index refresh. A pure deletion's old
        // line number may change when the preceding edit is staged.
        if let Some(HunkNavigation::AwaitingStage(target)) = self.navigation {
            self.navigation = Some(HunkNavigation::AppliedStage(target));
        }
    }

    fn jump_to_stage_target(&mut self, documents: &mut Documents, target: StageTarget) {
        if let Some((source, line)) = self.resolve_stage_target(target) {
            self.goto_patch_hunk(documents, source == SectionSource::Baseline, line, target);
            if !target.within_hunk {
                self.reveal_destination(source, line, false);
            } else if self.unified.is_none() && source == SectionSource::Baseline {
                self.follow_split_deletion();
            }
        }
    }

    fn reveal_destination(&mut self, source: SectionSource, line: usize, prefer_baseline: bool) {
        if self.unified.is_none() && !prefer_baseline && source == SectionSource::Baseline {
            self.follow_split_deletion();
        }
        self.navigation = Some(HunkNavigation::Reveal(source, line));
    }

    pub(crate) fn goto_patch_hunk(
        &mut self,
        documents: &mut Documents,
        baseline: bool,
        line: usize,
        target: StageTarget,
    ) {
        if target.within_hunk {
            self.focus = DiffFocus::from_baseline(baseline);
            if baseline {
                self.published.index.jump_to_line(BASELINE_VIEW, line);
            } else if let Some(current) = documents.text_for_view(self.pane) {
                current.jump_to_line(self.pane.view_id, line);
            }
            return;
        }
        if baseline {
            self.focus = DiffFocus::Baseline;
            select_hunk_line(&mut self.published.index, BASELINE_VIEW, line);
        } else {
            self.focus = DiffFocus::Current;
            select_patch_hunk(self.pane, line, documents);
        }
    }

    pub(crate) fn goto_hunk_line(
        &mut self,
        documents: &mut Documents,
        baseline: bool,
        line: usize,
    ) -> Result<()> {
        let baseline = baseline || self.is_worktree_deleted();
        self.focus = DiffFocus::from_baseline(baseline);
        if baseline {
            select_hunk_line(&mut self.published.index, BASELINE_VIEW, line);
        } else {
            let DocumentPane { buffer_id, view_id } = self.pane;
            documents.edit(buffer_id, view_id, |text| {
                select_hunk_line(text, view_id, line);
                Ok(TextEffect::default())
            })?;
        }
        Ok(())
    }

    pub(crate) fn move_hunk(
        &mut self,
        motion: HunkMotion,
        documents: &mut Documents,
    ) -> Result<()> {
        self.cancel_hunk_navigation();
        let count = self.take_hunk_count(documents);
        ensure!(
            self.comparison_matches_document(documents),
            "wait for the Git comparison to finish"
        );
        let prefer_baseline = !self.follows_current();
        let (source, cursor) = self.cursor_source_line(documents)?;
        let hunks = self.project_hunks().filter(|change| {
            let (rows, _) = source.comparison_ranges(change);
            motion.is_edge()
                || if motion.forward() {
                    rows.start > cursor
                } else {
                    rows.end <= cursor
                }
        });
        if let Some(change) = destination_hunk(hunks, motion, count) {
            let source = hunk_source(change, prefer_baseline);
            let line = source.comparison_ranges(change).0.start;
            self.goto_hunk_line(documents, source == SectionSource::Baseline, line)?;
            self.reveal_destination(source, line, prefer_baseline);
        }
        Ok(())
    }

    fn take_hunk_reveal(
        &mut self,
        documents: &Documents,
        height: usize,
    ) -> Option<(&AlignedChange, usize)> {
        if height == 0 {
            return None;
        }
        let Some(HunkNavigation::Reveal(source, line)) = self.navigation else {
            return None;
        };
        self.navigation = None;
        if self.cursor_source_line(documents).ok()? != (source, line) {
            return None;
        }
        let changes = &self.published.changes;
        let index = project::section_hunk_index(changes, source, line)?;
        let change = &changes[index];
        let before = line - source.comparison_ranges(&change.lines).0.start;
        Some((change, before))
    }

    fn reveal_split_hunk(&mut self, documents: &mut Documents, height: usize) {
        let baseline = self.focus.is_baseline();
        let Some((change, before)) = self.take_hunk_reveal(documents, height) else {
            return;
        };
        let offset = zess_ui::jump_cursor_offset(height, change.split.len(), before);
        let top =
            |lines: &Range<usize>| (lines.start + before).saturating_sub(offset).min(lines.end);
        self.split_scroll = SplitScroll {
            baseline: top(&change.lines.original),
            current: top(&change.lines.modified),
            aligned_on_hunk: true,
        };
        if baseline {
            self.published
                .index
                .set_view_top_line(BASELINE_VIEW, self.split_scroll.baseline);
        } else {
            let DocumentPane { buffer_id, view_id } = self.pane;
            documents.edit_existing_view(buffer_id, view_id, |text| {
                text.set_view_top_line(view_id, self.split_scroll.current);
            });
        }
    }

    pub(crate) fn move_to_view(&mut self, view: u64) {
        if let Some(current) = &mut self.published.current {
            current.displayed.move_view(self.pane.view_id, view);
        }
        self.pane.view_id = view;
    }

    pub(crate) const fn has_comparison(&self) -> bool {
        self.published.current.is_some()
    }

    fn retained_text(&self, documents: &Documents) -> Option<&TextBuffer> {
        self.published.retained_text(self.pane, documents)
    }

    pub(crate) fn awaiting_geometry(&self, documents: &Documents) -> bool {
        self.retained_text(documents).is_some()
    }

    fn displayed_text<'a>(&'a self, documents: &'a Documents) -> Option<&'a TextBuffer> {
        self.retained_text(documents)
            .or_else(|| documents.text(self.pane.buffer_id))
    }

    #[expect(
        clippy::too_many_lines,
        reason = "The unified viewport selects the source of each visible row and uses that choice for its text, gutter, cursor, and pointer hits."
    )]
    fn render_unified(
        &mut self,
        frame: &mut Frame,
        area: PreviewArea,
        focused: bool,
        documents: &mut Documents,
        loading: &str,
        numbers: LineNumbers,
    ) {
        let pane = self.pane;
        let heading = header(&self.target.path, area.width);
        let height = area.height.saturating_sub(1);
        let reveal = self
            .take_hunk_reveal(documents, height)
            .map(|(change, _)| change.display.clone());
        let geometry_available = self.has_comparison();
        let staged_marker = self.staged_marker();
        let comparison_ready = self
            .displayed_text(documents)
            .is_some_and(|text| self.published.matches(text));
        let DisplaySources {
            index: original_text,
            current: document,
            changes,
        } = self.published.display_sources(pane, documents);
        let Some(document) = document else {
            let mut rows = vec![heading];
            if !loading.is_empty() {
                rows.push(status_row(loading, area.width));
            }
            put_rows(frame, area, rows);
            return;
        };
        let current_lines = document.line_count();
        let baseline_lines = original_text.line_count();
        let gutter = gutter_width(baseline_lines.max(current_lines), area.width);
        let width = area.width - gutter;
        let baseline_view = original_text.view(BASELINE_VIEW);
        let baseline = self.focus.is_baseline();
        let view = if baseline {
            baseline_view
        } else {
            document.view(pane.view_id)
        };
        let split_scroll = if baseline {
            self.split_scroll.baseline
        } else {
            self.split_scroll.current
        };
        let viewport = self.unified.get_or_insert_with(|| UnifiedViewport {
            scroll: display_row(changes, split_scroll, baseline),
            ..UnifiedViewport::default()
        });
        viewport.layout(
            changes,
            baseline_lines,
            current_lines,
            height,
            (baseline, view),
            reveal,
        );

        let old_lines = visible_source_lines(
            viewport
                .rows
                .iter()
                .flatten()
                .filter_map(UnifiedRow::original),
        );
        let live_lines = visible_source_lines(
            viewport
                .rows
                .iter()
                .flatten()
                .filter_map(UnifiedRow::current),
        );
        let mut index = original_text.render_at(
            BASELINE_VIEW,
            width,
            old_lines.len(),
            old_lines.start,
            focused && baseline,
        );
        let mut current = document.render_at(
            pane.view_id,
            width,
            live_lines.len(),
            live_lines.start,
            focused && !baseline,
        );
        if focused {
            let (render, source): (_, fn(&UnifiedRow) -> Option<usize>) = if baseline {
                frame.cursor_shape =
                    CursorShape::for_mode(original_text.view(BASELINE_VIEW).mode());
                frame.prompt = original_text.pending_input(BASELINE_VIEW);
                (&index, UnifiedRow::original)
            } else {
                let mode = document.view(pane.view_id).mode();
                frame.cursor_shape = CursorShape::for_mode(mode);
                frame.prompt = document.pending_input(pane.view_id);
                (&current, UnifiedRow::current)
            };
            frame.cursor = projected_cursor(render, area, gutter, &viewport.rows, source);
        }
        self.baseline_hit.area = Some(area);
        self.baseline_hit.gutter = gutter;
        self.baseline_hit.positions.clear();
        self.worktree.area = Some(area);
        self.worktree.header_rows = 1;
        self.baseline_hit.header_rows = 1;
        self.worktree.gutter = gutter;
        self.worktree.positions.clear();

        let mut rows = vec![heading];
        for row in viewport.rows.iter().flatten() {
            let (old, mut original_hit) = rendered_row(&mut index, row.original()).unzip();
            let (new, mut current_hit) = rendered_row(&mut current, row.current()).unzip();
            let (mut rendered, line, change) = match row {
                UnifiedRow::Removed(line) => {
                    (old.unwrap_or_default(), *line, Some(ChangedLine::Deleted))
                }
                UnifiedRow::Current {
                    line,
                    original: None,
                } => (new.unwrap_or_default(), *line, Some(ChangedLine::Added)),
                UnifiedRow::Current {
                    line,
                    original: Some(original),
                } => {
                    let show_baseline = baseline && geometry_available;
                    if comparison_ready
                        && let (Some(original_hit), Some(current_hit)) =
                            (&mut original_hit, &mut current_hit)
                    {
                        let original_start = original_text.line_to_char(*original);
                        let current_start = document.line_to_char(*line);
                        let (source, target, from, to) = if show_baseline {
                            (original_hit, current_hit, original_start, current_start)
                        } else {
                            (current_hit, original_hit, current_start, original_start)
                        };
                        target.clear();
                        target.extend(source.iter().map(|position| position - from + to));
                    }
                    if show_baseline && let Some(old) = old {
                        (old, *line, None)
                    } else {
                        (new.unwrap_or_default(), *line, None)
                    }
                }
            };
            self.baseline_hit.positions.push(original_hit);
            self.worktree.positions.push(current_hit);
            let marker = change.and(staged_marker);
            let source = if baseline {
                row.original()
            } else {
                row.current()
            };
            let number = source.map_or(line + 1, |position| numbers.number_at(line + 1, position));
            render_line(
                &mut rendered,
                Some(number),
                area.width,
                gutter,
                change,
                marker,
            );
            rows.push(rendered);
        }
        put_rows(frame, area, rows);
    }

    #[expect(
        clippy::too_many_lines,
        reason = "The focused side establishes the scroll position for both panes, and each pane uses the corresponding source lines for its markers and pointer hits."
    )]
    fn render_split(
        &mut self,
        frame: &mut Frame,
        body: PreviewArea,
        focused: bool,
        documents: &mut Documents,
        loading: &str,
        numbers: LineNumbers,
    ) {
        let (index_area, worktree_area) = if body.width >= 24 {
            body.split_preview()
        } else {
            (PreviewArea { width: 0, ..body }, body)
        };
        if index_area.width == 0 || index_area.height <= 1 {
            self.focus = DiffFocus::Current;
        }
        let baseline_focused = focused && self.focus.is_baseline();
        let worktree_focused = focused && !self.focus.is_baseline();
        let old_numbers = if baseline_focused {
            numbers
        } else {
            LineNumbers::Absolute
        };
        let current_numbers = if worktree_focused {
            numbers
        } else {
            LineNumbers::Absolute
        };
        let staged_marker = self.staged_marker();
        let view_id = self.pane.view_id;
        let DisplaySources {
            index: original_text,
            current: document,
            changes,
        } = self.published.display_sources(self.pane, documents);
        let lines = document.as_ref().map_or(1, |text| text.line_count());
        let gutter = gutter_width(lines, worktree_area.width);
        let height = worktree_area.height - 1;
        let index_gutter = gutter_width(original_text.line_count(), index_area.width);
        let index_width = index_area.width - index_gutter;
        let baseline = self
            .focus
            .is_baseline()
            .then(|| original_text.render(BASELINE_VIEW, index_width, height, baseline_focused));
        let worktree = document.map(|text| {
            if worktree_focused {
                frame.cursor_shape = CursorShape::for_mode(text.view(view_id).mode());
                frame.prompt = text.pending_input(view_id);
            }
            let width = worktree_area.width - gutter;
            if let Some(baseline) = &baseline {
                let first =
                    self.split_scroll
                        .other_top(changes, SectionSource::Baseline, baseline.scroll);
                text.render_at(view_id, width, height, first, false)
            } else {
                text.render(view_id, width, height, worktree_focused)
            }
        });
        let mut rows = vec![header(&self.target.path, worktree_area.width)];
        let scroll = worktree.as_ref().map_or(0, |render| render.scroll);
        if let Some(render) = worktree {
            for (offset, mut row) in render.rows.into_iter().enumerate() {
                let line = scroll + offset;
                let i = changes.partition_point(|change| change.lines.modified.end <= line);
                let change = changes
                    .get(i)
                    .filter(|change| change.lines.modified.contains(&line))
                    .map(|_| ChangedLine::Added);
                if change.is_none()
                    && index_area.width == 0
                    && matches!(
                        self.comparison_lines.line_mark(lines, line),
                        Some(ChangedLine::Deleted)
                    )
                {
                    prepend_gutter(
                        &mut row,
                        Some(current_numbers.number(line)),
                        gutter,
                        Some(ChangedLine::Deleted),
                        staged_marker,
                    );
                } else {
                    let marker = change.and(staged_marker);
                    render_line(
                        &mut row,
                        Some(current_numbers.number(line)),
                        worktree_area.width,
                        gutter,
                        change,
                        marker,
                    );
                }
                rows.push(row);
            }
            self.worktree.area = Some(worktree_area);
            self.worktree.header_rows = 1;
            self.worktree.gutter = gutter;
            self.worktree.positions = render.hit_positions.into_iter().map(Some).collect();
            if worktree_focused {
                frame.cursor = render.cursor.and_then(|(x, y)| {
                    Some((
                        u16::try_from(worktree_area.x + gutter + usize::from(x)).ok()?,
                        u16::try_from(worktree_area.y + 1 + usize::from(y)).ok()?,
                    ))
                });
            }
        } else if height > 0 && !loading.is_empty() {
            rows.push(status_row(loading, worktree_area.width));
        }
        if index_area.width > 0 {
            self.baseline_hit.area = Some(index_area);
            self.baseline_hit.header_rows = 1;
            let mut index_rows = vec![header("", index_area.width)];
            let render = baseline.unwrap_or_else(|| {
                let first = self
                    .split_scroll
                    .other_top(changes, SectionSource::Current, scroll);
                original_text.render_at(BASELINE_VIEW, index_width, height, first, false)
            });
            self.baseline_hit.gutter = index_gutter;
            self.baseline_hit.positions = render.hit_positions.into_iter().map(Some).collect();
            if baseline_focused {
                frame.cursor = render.cursor.and_then(|(x, y)| {
                    Some((
                        u16::try_from(index_area.x + index_gutter + usize::from(x)).ok()?,
                        u16::try_from(index_area.y + 1 + usize::from(y)).ok()?,
                    ))
                });
                frame.cursor_shape =
                    CursorShape::for_mode(original_text.view(BASELINE_VIEW).mode());
                frame.prompt = original_text.pending_input(BASELINE_VIEW);
            }
            self.split_scroll.baseline = render.scroll;
            for (offset, mut row) in render.rows.into_iter().enumerate() {
                let line = render.scroll + offset;
                let i = changes.partition_point(|change| change.lines.original.end <= line);
                let change = changes
                    .get(i)
                    .filter(|change| change.lines.original.contains(&line))
                    .map(|_| ChangedLine::Deleted);
                let marker = change.and(staged_marker);
                render_line(
                    &mut row,
                    Some(old_numbers.number(line)),
                    index_area.width,
                    index_gutter,
                    change,
                    marker,
                );
                index_rows.push(row);
            }
            put_rows(frame, index_area, index_rows);
        }
        put_rows(frame, worktree_area, rows);
        self.split_scroll.current = scroll;
    }

    pub(crate) fn render(
        &mut self,
        frame: &mut Frame,
        area: PreviewArea,
        focused: bool,
        documents: &mut Documents,
        loading: &str,
        text_options: Option<&serde_json::Value>,
    ) {
        if area.width == 0 || area.height == 0 {
            self.clear_section_hit();
            return;
        }
        let mut body = area;
        if area.height >= 3 {
            body.height -= 1;
        }
        self.clear_section_hit();
        if let Some(HunkNavigation::AppliedStage(target)) = self.navigation
            && !self.awaiting_baseline
            && self.section_layout_ready(documents)
        {
            self.navigation = None;
            self.jump_to_stage_target(documents, target);
        }
        let numbers = self.active_view(documents).map_or_default(|view| {
            LineNumbers::new(text_options, view.mode(), focused, view.cursor().0)
        });
        if self.layout.at_width(body.width) == Layout::Unified {
            self.render_unified(frame, body, focused, documents, loading, numbers);
        } else {
            self.unified = None;
            self.reveal_split_hunk(documents, body.height.saturating_sub(1));
            self.render_split(frame, body, focused, documents, loading, numbers);
        }
        self.published.remember_view(self.pane, documents);
        let DocumentPane { buffer_id, view_id } = self.pane;
        if body.height < area.height {
            let (mode, (row, column)) = if self.focus.is_baseline() {
                let view = self.published.index.view(BASELINE_VIEW);
                (view.mode(), view.cursor())
            } else {
                (
                    documents.mode(buffer_id, view_id).unwrap_or("normal"),
                    documents.position(buffer_id, view_id).unwrap_or_default(),
                )
            };
            let status = format!("{mode}  {}  {}:{}", self.target.path, row + 1, column + 1);
            let status_area = PreviewArea {
                y: area.y + body.height,
                height: 1,
                ..area
            };
            put_rows(frame, status_area, vec![status_row(&status, area.width)]);
        }
    }

    pub(crate) fn index_hit(&self, event: &MouseEvent) -> bool {
        self.unified.is_none() && self.baseline_hit.contains(event)
    }

    pub(crate) fn mouse(
        &mut self,
        event: &MouseEvent,
        scroll_lines: usize,
        documents: &mut Documents,
    ) -> Result<bool> {
        if event.kind == MouseKind::Release {
            return Ok(std::mem::take(&mut self.baseline_hit.dragging)
                | std::mem::take(&mut self.worktree.dragging));
        }
        let scrolling = matches!(event.kind, MouseKind::ScrollUp | MouseKind::ScrollDown);
        if self.worktree.contains(event) || self.baseline_hit.contains(event) {
            if !scrolling && self.awaiting_geometry(documents) {
                return Ok(true);
            }
            self.cancel_hunk_navigation();
        }
        let extend = event.kind == MouseKind::Drag;
        let distance = isize::try_from(scroll_lines).unwrap_or(isize::MAX);
        let delta = match event.kind {
            MouseKind::ScrollUp => -distance,
            MouseKind::ScrollDown => distance,
            _ => 0,
        };
        let unified_baseline = if let Some(viewport) = &mut self.unified
            && let Some(area) = self.worktree.area
            && self.worktree.contains(event)
        {
            if scrolling {
                self.baseline_hit.dragging = false;
                self.worktree.dragging = false;
                viewport.scroll = zess_ui::scroll_by_rows(
                    viewport.scroll,
                    delta,
                    viewport.line_count,
                    area.height.saturating_sub(self.worktree.header_rows),
                );
                viewport.top_line = None;
                self.set_scroll_mode(documents, ScrollMode::UserControlled);
                return Ok(true);
            }
            let Some(row) = usize::from(event.row)
                .checked_sub(area.y + self.worktree.header_rows)
                .and_then(|offset| viewport.rows.get(offset))
                .and_then(Option::as_ref)
            else {
                return Ok(true);
            };
            Some(match row {
                UnifiedRow::Removed(_) => true,
                UnifiedRow::Current { original, .. } => {
                    extend && original.is_some() && self.baseline_hit.dragging
                }
            })
        } else {
            None
        };
        let baseline = unified_baseline.unwrap_or_else(|| self.baseline_hit.contains(event));
        let worktree = self.worktree.contains(event);
        let to_baseline = if scrolling {
            self.focus.is_baseline() && (baseline || worktree)
        } else {
            baseline
        };
        if to_baseline {
            if scrolling {
                self.baseline_hit.dragging = false;
                self.published.index.scroll_view(BASELINE_VIEW, 0, delta);
            } else if !extend || self.baseline_hit.dragging {
                self.focus_side(SectionSource::Baseline, documents);
                if let Some(position) = self.baseline_hit.position(event) {
                    select_with_mouse(&mut self.published.index, BASELINE_VIEW, position, extend)?;
                    self.baseline_hit.dragging = true;
                }
            }
            return Ok(true);
        }
        let is_comparison_hit = worktree || (baseline && self.worktree.area.is_some());
        if !is_comparison_hit {
            return Ok(extend && (self.baseline_hit.dragging || self.worktree.dragging));
        }
        let DocumentPane { buffer_id, view_id } = self.pane;
        if scrolling {
            self.worktree.dragging = false;
            if self.awaiting_geometry(documents)
                && let Some(snapshot) = self.published.current.as_mut()
            {
                snapshot.displayed.scroll_view(view_id, 0, delta);
                if let Some(live) = documents.text_for_view(self.pane) {
                    live.scroll_view_to_line(view_id, snapshot.displayed.view(view_id).scroll());
                }
            } else if let Some(live) = documents.text_for_view(self.pane) {
                live.scroll_view(view_id, 0, delta);
            }
        } else if worktree
            && (!extend || self.worktree.dragging)
            && !documents.is_reloading(buffer_id)
        {
            if let Some(position) = self.worktree.position(event) {
                documents.edit(buffer_id, view_id, |text| {
                    select_with_mouse(text, view_id, position, extend)
                })?;
                self.worktree.dragging = true;
            }
            self.focus_side(SectionSource::Current, documents);
        }
        Ok(true)
    }
}
