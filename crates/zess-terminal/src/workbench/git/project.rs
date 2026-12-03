use std::{
    collections::{HashMap, HashSet},
    time::Instant,
};

use zess_plugin::{
    HunkMotion, ProjectDiffFoldCommand, StatusContent, StatusContext, StatusPosition,
};
use zess_ui::{FrameRow, ScrollDirection, Span, fit};

use super::*;
use crate::{
    pages::live_diff::Layout,
    statusline::{LOADING_DELAY, Statuslines, Target},
};

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
struct SectionPosition {
    file: usize,
    row: usize,
}

enum SectionEntry {
    Row(usize),
    Baseline(usize),
    End,
}

struct CachedSection {
    revision: u64,
    loading_deadline: Instant,
    content: Result<DiffEditor, GitComparisonUnavailable>,
}

struct SectionLoading<'a> {
    text: &'a str,
    comparison: Option<(&'a DiffTarget, Instant)>,
}

#[derive(Clone, Copy)]
pub(super) enum ProjectRead {
    Active,
    Viewport,
    Hunk,
}

#[derive(Clone, Copy)]
pub(super) struct SymbolSelection {
    subscription: u64,
    line: usize,
    pub(super) source: zess_plugin::SymbolSourceFingerprint,
}

struct PendingSymbolJump {
    selected: SymbolSelection,
    target: DiffTarget,
    version: u64,
    buffer: u64,
    revision: u64,
}

struct HunkJump {
    motion: HunkMotion,
    file: usize,
    baseline: bool,
    from_cursor: bool,
    remaining: usize,
    destination: Option<(usize, usize)>,
}

pub(super) struct ProjectDiff {
    pub(super) view_id: u64,
    pub(super) side: DiffSide,
    files: Vec<DiffTarget>,
    sections: HashMap<(DiffSide, DiffTarget), CachedSection>,
    pub(super) previous: Option<DocumentPane>,
    pub(super) revision: u64,
    active: usize,
    top: SectionPosition,
    direction: ScrollDirection,
    layout: Layout,
    folds_open: bool,
    area: Option<PreviewArea>,
    // The cursor can stay away from the viewport while reading with the mouse wheel.
    cursor: Option<SectionPosition>,
    enter_row: Option<SectionEntry>,
    pending_symbol: Option<PendingSymbolJump>,
    hunk_jump: Option<HunkJump>,
    drag_file: Option<usize>,
}

impl ProjectDiff {
    fn new(previous: Option<DocumentPane>, view_id: u64, side: DiffSide) -> Self {
        Self {
            previous,
            view_id,
            side,
            files: Vec::new(),
            sections: HashMap::new(),
            revision: 0,
            active: 0,
            top: SectionPosition::default(),
            direction: ScrollDirection::Down,
            layout: Layout::Unified,
            folds_open: false,
            area: None,
            cursor: None,
            enter_row: None,
            pending_symbol: None,
            hunk_jump: None,
            drag_file: None,
        }
    }

    fn find(&self, id: &str) -> Option<usize> {
        let (scope, path) = id.split_once(':')?;
        if scope != self.prefix() {
            return None;
        }
        self.files.iter().position(|target| target.path == path)
    }

    fn prefix(&self) -> &str {
        match self.side {
            DiffSide::Staged => "staged",
            DiffSide::Unstaged => "unstaged",
        }
    }

    fn selection(&self) -> Option<String> {
        Some(format!(
            "{}:{}",
            self.prefix(),
            self.files.get(self.active)?.path
        ))
    }

    fn key(&self, file: usize) -> Option<(DiffSide, DiffTarget)> {
        Some((self.side, self.files.get(file)?.clone()))
    }

    fn editor(&self, file: usize) -> Option<&DiffEditor> {
        self.sections.get(&self.key(file)?)?.content.as_ref().ok()
    }

    fn editor_mut(&mut self, file: usize) -> Option<&mut DiffEditor> {
        self.sections
            .get_mut(&self.key(file)?)?
            .content
            .as_mut()
            .ok()
    }

    pub(super) fn retain_comparison_documents(
        &mut self,
        owns: &BTreeSet<u64>,
        in_use: &mut BTreeSet<u64>,
    ) {
        let files = self.files.iter().collect::<HashSet<_>>();
        self.sections.retain(|(side, target), cached| {
            let Ok(editor) = &cached.content else {
                return true;
            };
            let buffer = editor.pane.buffer_id;
            if !owns.contains(&buffer) {
                return true;
            }
            if *side != self.side || !files.contains(target) {
                return false;
            }
            in_use.insert(buffer);
            true
        });
    }

    pub(super) fn discard_comparison_documents(&mut self, owns: &BTreeSet<u64>) {
        self.sections.retain(|_, cached| {
            !cached
                .content
                .as_ref()
                .is_ok_and(|editor| owns.contains(&editor.pane.buffer_id))
        });
    }

    pub(super) fn active_editor(&self) -> Option<&DiffEditor> {
        self.editor(self.active)
    }

    pub(super) fn active_editor_mut(&mut self) -> Option<&mut DiffEditor> {
        self.editor_mut(self.active)
    }

    pub(super) fn active_fresh(&self) -> bool {
        self.key(self.active)
            .and_then(|key| self.sections.get(&key))
            .is_some_and(|cached| cached.revision == self.revision)
    }

    pub(super) fn active_unavailable(&self) -> bool {
        self.key(self.active)
            .and_then(|key| self.sections.get(&key))
            .is_some_and(|cached| cached.revision == self.revision && cached.content.is_err())
    }

    fn set_top(&mut self, top: SectionPosition) {
        self.direction = match top.cmp(&self.top) {
            std::cmp::Ordering::Less => ScrollDirection::Up,
            std::cmp::Ordering::Greater => ScrollDirection::Down,
            std::cmp::Ordering::Equal => return,
        };
        self.top = top;
    }

    fn jump(&mut self, file: usize) {
        self.hunk_jump = None;
        self.active = file;
        self.set_top(SectionPosition { file, row: 0 });
        self.cursor = None;
        self.enter_row = Some(SectionEntry::Row(0));
        self.drag_file = None;
    }

    fn update_files(&mut self, side: DiffSide, files: Vec<DiffTarget>, primary: Option<&str>) {
        if self.side == side && self.files == files {
            return;
        }
        self.hunk_jump = None;
        let previous_active = self.files.get(self.active).cloned();
        let previous_top = self.files.get(self.top.file).cloned();
        let same_side = self.side == side;
        self.side = side;
        self.files = files;
        let primary = primary.and_then(|id| self.find(id));
        let active = primary
            .or_else(|| {
                self.files
                    .iter()
                    .position(|target| Some(target) == previous_active.as_ref())
            })
            .unwrap_or_else(|| self.active.min(self.files.len().saturating_sub(1)));
        if same_side
            && self.files.get(active) == previous_active.as_ref()
            && let Some(top) = self
                .files
                .iter()
                .position(|target| Some(target) == previous_top.as_ref())
        {
            if let Some(cursor) = &mut self.cursor {
                cursor.file = active;
            }
            self.active = active;
            self.top.file = top;
        } else {
            self.jump(active);
        }
    }

    pub(super) fn invalidate_comparisons(&mut self) {
        self.hunk_jump = None;
        self.revision += 1;
    }

    fn effective_layout(&self) -> Layout {
        self.layout
            .at_width(self.area.map_or(usize::MAX, |area| area.width))
    }

    fn rows(&self, file: usize, documents: &Documents) -> usize {
        // The first row of every section is its file header.
        1 + self.editor(file).map_or(1, |editor| {
            editor.section_len(documents, self.effective_layout())
        })
    }

    fn shifted(
        &self,
        mut position: SectionPosition,
        delta: isize,
        documents: &Documents,
    ) -> SectionPosition {
        let mut remaining = delta.unsigned_abs();
        while remaining > 0 {
            if delta >= 0 {
                let rows = self.rows(position.file, documents);
                let available = rows.saturating_sub(position.row);
                if remaining < available {
                    position.row += remaining;
                    break;
                }
                if position.file + 1 == self.files.len() {
                    position.row = rows.saturating_sub(1);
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
                position.row = self.rows(position.file, documents).saturating_sub(1);
            }
        }
        position
    }

    fn scroll(&mut self, delta: isize, documents: &Documents) {
        self.hunk_jump = None;
        if self.files.is_empty() {
            return;
        }
        let next = self.shifted(self.top, delta, documents);
        if next.file != self.top.file || self.active != next.file {
            self.active = next.file;
            self.enter_row = Some(SectionEntry::Row(next.row.saturating_sub(1)));
        }
        self.set_top(next);
    }

    pub(super) const fn toggle_layout(&mut self) {
        self.layout.toggle();
        self.cursor = None;
    }

    pub(super) fn fold_command(
        &mut self,
        command: ProjectDiffFoldCommand,
        documents: &mut Documents,
    ) {
        use ProjectDiffFoldCommand::*;

        let layout = self.effective_layout();
        let top = self.top.row.checked_sub(1).and_then(|row| {
            self.editor(self.top.file)
                .map(|editor| editor.section_unfolded_row(documents, layout, row))
        });
        if matches!(command, OpenAll | CloseAll) {
            let open = matches!(command, OpenAll);
            self.folds_open = open;
            for cache in self.sections.values_mut() {
                if let Ok(editor) = &mut cache.content {
                    editor.set_section_folds_open(open);
                }
            }
            if let Some(editor) = self.active_editor_mut() {
                editor.take_hunk_count(documents);
                if !open {
                    editor.keep_section_cursor_on_fold(documents, layout);
                }
            }
        } else if let Some(editor) = self.active_editor_mut() {
            editor.section_fold_command(documents, layout, command);
        }
        if let Some(top) = top
            && let Some(editor) = self.editor(self.top.file)
        {
            self.top.row = 1 + editor.section_display_row(documents, layout, top);
        }
        self.cursor = None;
    }

    fn cursor_position(&self, documents: &Documents) -> Option<SectionPosition> {
        let row = if let Some(editor) = self.active_editor() {
            1 + editor.section_cursor(documents, self.effective_layout())
        } else if self.active_unavailable() {
            1
        } else {
            return None;
        };
        Some(SectionPosition {
            file: self.active,
            row,
        })
    }

    pub(super) fn move_across_sections(&mut self, down: bool, documents: &mut Documents) -> bool {
        let at_edge = self.active_editor().map_or_else(
            || self.active_unavailable(),
            |editor| editor.at_section_edge(documents, down),
        );
        if !at_edge {
            return false;
        }
        let (next, entry) = if down && self.active + 1 < self.files.len() {
            (self.active + 1, SectionEntry::Row(0))
        } else if !down && self.active > 0 {
            (self.active - 1, SectionEntry::End)
        } else {
            return false;
        };
        if let Some(editor) = self.active_editor_mut() {
            if let Some(text) = editor.active_baseline_mut() {
                text.cancel_pending_command(BASELINE_VIEW);
            } else {
                let pane = editor.pane;
                documents.edit_existing_view(pane.buffer_id, pane.view_id, |text| {
                    text.cancel_pending_command(pane.view_id);
                });
            }
        }
        self.active = next;
        self.enter_row = Some(entry);
        self.cursor = None;
        true
    }

    pub(super) fn half_page(&mut self, down: bool, documents: &mut Documents) -> bool {
        if self.files.is_empty() {
            return false;
        }
        let take_count = |text: &mut zess_text::TextBuffer, view_id| {
            let view = text.view(view_id);
            if view.mode() != "normal" {
                return None;
            }
            let count = view.command_count().value().unwrap_or(1);
            text.cancel_pending_command(view_id);
            Some(count)
        };
        let mut baseline = false;
        let count = self.active_editor_mut().map_or(Some(1), |editor| {
            if let Some(text) = editor.active_baseline_mut() {
                baseline = true;
                take_count(text, BASELINE_VIEW)
            } else {
                let pane = editor.pane;
                documents
                    .edit_existing_view(pane.buffer_id, pane.view_id, |text| {
                        take_count(text, pane.view_id)
                    })
                    .unwrap_or(Some(1))
            }
        });
        let Some(count) = count else {
            return false;
        };
        let direction = if down {
            ScrollDirection::Down
        } else {
            ScrollDirection::Up
        };
        let height = self.area.map_or(1, |area| area.height.saturating_sub(1));
        let motion = zess_ui::HalfPageScroll::new(height, count, direction);
        let distance = isize::try_from(motion.distance()).unwrap_or(isize::MAX);
        let delta = if down { distance } else { -distance };
        let cursor = self.cursor_position(documents).unwrap_or(self.top);
        let target = self.shifted(cursor, delta, documents);
        self.set_top(self.shifted(self.top, delta, documents));
        let row = target.row.saturating_sub(1);
        self.enter_row = if target.file == self.active && baseline {
            Some(SectionEntry::Baseline(row))
        } else {
            Some(SectionEntry::Row(row))
        };
        self.active = target.file;
        self.cursor = None;
        true
    }

    fn enter(&mut self, documents: &mut Documents) -> bool {
        let (row, baseline) = match self.enter_row {
            Some(SectionEntry::Row(row)) => (row, false),
            Some(SectionEntry::Baseline(row)) => (row, true),
            Some(SectionEntry::End) => (self.rows(self.active, documents).saturating_sub(2), false),
            None => return false,
        };
        let layout = self.effective_layout();
        if let Some(editor) = self.active_editor_mut()
            && editor.section_layout_ready(documents)
        {
            editor.goto_section_row(documents, layout, row, baseline);
            self.enter_row = None;
            self.cursor = (self.active == self.top.file)
                .then(|| self.cursor_position(documents))
                .flatten();
            return true;
        }
        false
    }

    fn needed(&self, file: usize) -> Option<DiffTarget> {
        let key = self.key(file)?;
        if self
            .sections
            .get(&key)
            .is_some_and(|cached| cached.revision == self.revision)
        {
            return None;
        }
        Some(key.1)
    }

    fn begin_hunk_jump(
        &mut self,
        motion: HunkMotion,
        sidebar_count: Option<usize>,
        documents: &mut Documents,
    ) {
        if self.files.is_empty() {
            return;
        }
        let mut baseline = false;
        let count = sidebar_count.unwrap_or_else(|| {
            self.active_editor_mut().map_or(1, |editor| {
                baseline = editor.active_baseline().is_some();
                editor.take_hunk_count(documents)
            })
        });
        let file = match motion {
            HunkMotion::First => 0,
            HunkMotion::Last => self.files.len() - 1,
            _ => self.active,
        };
        self.hunk_jump = Some(HunkJump {
            motion,
            file,
            baseline,
            from_cursor: !motion.is_edge(),
            remaining: if motion.is_edge() { 1 } else { count },
            destination: None,
        });
    }

    fn advance_hunk_jump(&mut self, documents: &mut Documents) -> bool {
        let Some(mut jump) = self.hunk_jump.take() else {
            return false;
        };
        while jump.remaining > 0 {
            if self.needed(jump.file).is_some() {
                self.hunk_jump = Some(jump);
                return false;
            }
            if let Some(editor) = self.editor(jump.file) {
                let Some(mut lines) =
                    editor.hunk_lines(documents, jump.motion, jump.baseline, jump.from_cursor)
                else {
                    self.hunk_jump = Some(jump);
                    return false;
                };
                while jump.remaining > 0 {
                    let line = if jump.motion.forward() {
                        lines.next()
                    } else {
                        lines.next_back()
                    };
                    let Some(line) = line else {
                        break;
                    };
                    jump.destination = Some((jump.file, line));
                    jump.remaining -= 1;
                }
            }
            let next = if jump.motion.forward() {
                (jump.file + 1 < self.files.len()).then_some(jump.file + 1)
            } else {
                jump.file.checked_sub(1)
            };
            let Some(file) = next else {
                break;
            };
            jump.file = file;
            jump.from_cursor = false;
        }
        let Some((file, line)) = jump.destination else {
            return false;
        };
        let Some(editor) = self
            .editor_mut(file)
            .filter(|editor| editor.section_layout_ready(documents))
        else {
            return false;
        };
        editor
            .goto_hunk_line(documents, jump.baseline, line)
            .expect("the hunk came from a loaded document");
        if file != self.active {
            self.jump(file);
        }
        self.enter_row = None;
        self.cursor = None;
        true
    }

    fn viewport_read(&self, documents: &Documents) -> Option<DiffTarget> {
        if let Some(target) = self.needed(self.active) {
            return Some(target);
        }
        let height = self.area?.height.saturating_sub(1);
        if height == 0 {
            return None;
        }
        let mut remaining = height;
        let mut row = self.top.row;
        for file in self.top.file..self.files.len() {
            if let Some(target) = self.needed(file) {
                return Some(target);
            }
            if self
                .editor(file)
                .is_some_and(|editor| !editor.section_layout_ready(documents))
            {
                // Wait for the real layout before looking beyond this section.
                return None;
            }
            let rows = self.rows(file, documents).saturating_sub(row);
            if remaining <= rows {
                let margin = height.div_ceil(2);
                let above = if self.top.row <= margin {
                    self.top
                        .file
                        .checked_sub(1)
                        .and_then(|file| self.needed(file))
                } else {
                    None
                };
                let below = if rows - remaining <= margin {
                    self.needed(file + 1)
                } else {
                    None
                };
                return match self.direction {
                    ScrollDirection::Up => above.or(below),
                    ScrollDirection::Down => below.or(above),
                };
            }
            remaining -= rows;
            row = 0;
        }
        None
    }

    pub(super) fn update_baseline(
        &mut self,
        buffer: u64,
        baseline: &IndexSnapshot,
        lines: Option<&ComparisonLines>,
    ) {
        for cache in self.sections.values_mut() {
            if let Ok(editor) = &mut cache.content
                && editor.pane.buffer_id == buffer
            {
                editor.set_baseline(baseline.clone());
                if let Some(lines) = lines {
                    editor.share_comparison_lines(lines.clone());
                }
            }
        }
    }

    pub(super) fn poll(&mut self, documents: &mut Documents) -> bool {
        let mut changed = false;
        for cache in self.sections.values_mut() {
            if let Ok(editor) = &mut cache.content {
                changed |= editor.poll_comparison(documents);
            }
        }
        changed | self.enter(documents)
    }

    fn render(
        &mut self,
        frame: &mut Frame,
        area: PreviewArea,
        documents: &mut Documents,
        focused: bool,
        loading: &SectionLoading<'_>,
        statuslines: &mut Statuslines,
    ) {
        self.area = Some(area);
        if self.files.is_empty() {
            return;
        }
        for cache in self.sections.values_mut() {
            if let Ok(editor) = &mut cache.content {
                editor.clear_section_hit();
            }
        }
        let layout = self.effective_layout();
        if self.enter_row.is_none()
            && let Some(editor) = self.active_editor_mut()
        {
            editor.reveal_section_cursor(documents, layout);
        }
        let height = area.height.saturating_sub(1);
        self.top.row = self
            .top
            .row
            .min(self.rows(self.top.file, documents).saturating_sub(1));
        let cursor = self.cursor_position(documents);
        if cursor != self.cursor
            && let Some(cursor) = cursor
        {
            let offset = isize::try_from(height.saturating_sub(1)).unwrap_or(isize::MAX);
            let bottom = self.shifted(self.top, offset, documents);
            if cursor < self.top {
                self.set_top(cursor);
            } else if cursor > bottom {
                self.set_top(self.shifted(cursor, -offset, documents));
            }
        }
        self.cursor = cursor;

        let mut y = 0;
        let mut row = self.top.row;
        for file in self.top.file..self.files.len() {
            if y == height {
                break;
            }
            if row == 0 {
                add_rows(
                    frame,
                    PreviewArea {
                        y: area.y + y,
                        height: 1,
                        ..area
                    },
                    vec![FrameRow {
                        spans: vec![Span {
                            text: fit(&self.files[file].path, area.width),
                            style: "status".into(),
                            base_style: None,
                        }],
                    }],
                );
                y += 1;
                row = 1;
                if y == height {
                    break;
                }
            }
            let body_height = (height - y).min(self.rows(file, documents).saturating_sub(row));
            let body = PreviewArea {
                y: area.y + y,
                height: body_height,
                ..area
            };
            let target = &self.files[file];
            let cache = self.sections.get_mut(&(self.side, target.clone()));
            match cache {
                Some(CachedSection {
                    content: Ok(editor),
                    ..
                }) if documents.contains(editor.pane.buffer_id) => {
                    let active = self.active == file && focused;
                    editor.render_section(frame, body, documents, layout, row - 1, active);
                }
                cache if row == 1 && body_height > 0 && body.width > 0 => {
                    let deadline = loading
                        .comparison
                        .filter(|(pending, _)| *pending == target)
                        .map(|(_, deadline)| deadline)
                        .or_else(|| {
                            let cache = cache.as_ref()?;
                            let editor = cache.content.as_ref().ok()?;
                            (cache.revision == self.revision
                                && documents.is_waiting_for_document(editor.pane.buffer_id))
                            .then_some(cache.loading_deadline)
                        });
                    let message = if let Some(deadline) = deadline {
                        (!loading.text.is_empty() && statuslines.show_loading_at(deadline))
                            .then_some((loading.text, "status"))
                    } else {
                        cache
                            .and_then(|cached| cached.content.as_ref().err())
                            .map(|error| (comparison_message(error), "error"))
                    };
                    if let Some((text, style)) = message {
                        add_rows(
                            frame,
                            body,
                            vec![FrameRow {
                                spans: vec![Span {
                                    text: fit(text, body.width),
                                    style: style.into(),
                                    base_style: None,
                                }],
                            }],
                        );
                    }
                }
                _ => {}
            }
            y += body_height;
            row = 0;
        }
    }

    fn mouse(
        &mut self,
        event: &MouseEvent,
        scroll_lines: usize,
        documents: &mut Documents,
    ) -> Result<bool> {
        if matches!(event.kind, MouseKind::Drag | MouseKind::Release)
            && let Some(file) = self.drag_file
        {
            if event.kind == MouseKind::Release {
                self.drag_file = None;
            }
            if let Some(editor) = self.editor_mut(file) {
                editor.mouse(event, scroll_lines, documents)?;
            }
            return Ok(true);
        }
        let Some(area) = self.area else {
            return Ok(false);
        };
        if !area.contains(event.column.into(), event.row.into()) {
            return Ok(false);
        }
        let distance = isize::try_from(scroll_lines).unwrap_or(isize::MAX);
        match event.kind {
            MouseKind::ScrollUp => self.scroll(-distance, documents),
            MouseKind::ScrollDown => self.scroll(distance, documents),
            MouseKind::Press | MouseKind::DoubleClick if !self.files.is_empty() => {
                self.hunk_jump = None;
                let y = usize::from(event.row) - area.y;
                if y < area.height.saturating_sub(1) {
                    let position = self.shifted(
                        self.top,
                        isize::try_from(y).unwrap_or(isize::MAX),
                        documents,
                    );
                    let changed_file = self.active != position.file;
                    self.active = position.file;
                    let layout = self.effective_layout();
                    if let Some(row) = position.row.checked_sub(1)
                        && let Some(editor) = self.active_editor_mut()
                        && editor.fold_gutter_contains(event)
                        && editor.expand_section_row(documents, layout, row)
                    {
                        if changed_file {
                            editor.goto_section_row(documents, layout, row, false);
                        }
                        self.drag_file = None;
                        self.enter_row = None;
                        self.cursor = self.cursor_position(documents);
                        return Ok(true);
                    }
                    self.enter_row = Some(SectionEntry::Row(position.row.saturating_sub(1)));
                    if let Some(editor) = self.active_editor_mut()
                        && editor.mouse(event, scroll_lines, documents)?
                    {
                        self.drag_file = Some(position.file);
                        self.enter_row = None;
                    }
                }
            }
            _ => {}
        }
        Ok(true)
    }
}

impl Workbench {
    pub(super) fn cancel_git_project_hunk_jump(&mut self) {
        if let Some(project) = self.git.as_mut().and_then(|git| git.project.as_mut()) {
            project.hunk_jump = None;
        }
    }

    pub(super) fn poll_git_project_hunk_jump(&mut self) -> bool {
        if !self.active_git_project() && !self.git_sidebar_focused() {
            self.cancel_git_project_hunk_jump();
            return false;
        }
        let moved = self
            .git
            .as_mut()
            .and_then(|git| git.project.as_mut())
            .is_some_and(|project| project.advance_hunk_jump(&mut self.documents));
        if moved {
            self.focus_git_project_editor();
            self.sync_git_project_sidebar();
            self.activate_git_project();
        } else {
            self.read_git_project(ProjectRead::Hunk);
        }
        moved
    }

    pub(super) fn begin_git_project_hunk_jump(&mut self, motion: HunkMotion) {
        let sidebar_count = self
            .git_sidebar_focused()
            .then(|| std::mem::take(&mut self.page_count).value().unwrap_or(1));
        if let Some(project) = self.git.as_mut().and_then(|git| git.project.as_mut()) {
            project.begin_hunk_jump(motion, sidebar_count, &mut self.documents);
            self.poll_git_project_hunk_jump();
        }
    }
    pub(super) fn open_git_project_symbols(&mut self, state: &SessionSnapshot) -> Result<()> {
        anyhow::ensure!(
            self.git_sidebar_focused() || self.active_git_project(),
            "open a Project Diff to search its symbols"
        );
        self.update_git_project(state);
        let project = self
            .git
            .as_ref()
            .and_then(|git| git.project.as_ref())
            .context("wait for Git changes to finish loading")?;
        let side = project.side;
        let targets = project.files.clone();
        self.focus_git_project_editor();
        self.pages.open_project_symbols(side, targets);
        Ok(())
    }

    pub(super) fn open_git_project_symbol(&mut self) -> Result<()> {
        let Some((side, entry)) = self.pages.selected_project_symbol() else {
            return Ok(());
        };
        let selected = SymbolSelection {
            subscription: self
                .pages
                .subscription()
                .context("The symbol search is no longer open")?,
            line: entry.symbol.line,
            source: entry.source,
        };
        let git = self.git.as_mut().context("The Project Diff has changed")?;
        let project = git
            .project
            .as_mut()
            .filter(|project| project.side == side)
            .context("the Project Diff has changed")?;
        anyhow::ensure!(
            project.files.contains(&entry.target),
            "the file is no longer in the Project Diff"
        );
        project.pending_symbol = None;
        let request = ComparisonRequest {
            view_id: Some(project.view_id),
            side,
            target: entry.target.clone(),
            intent: ComparisonIntent::Symbol {
                revision: project.revision,
                selected,
            },
        };
        git.read_comparison(request);
        Ok(())
    }

    fn still_selects_symbol(
        &self,
        side: DiffSide,
        target: &DiffTarget,
        selected: SymbolSelection,
    ) -> bool {
        self.pages.subscription() == Some(selected.subscription)
            && self
                .pages
                .selected_project_symbol()
                .is_some_and(|(current_side, entry)| {
                    current_side == side
                        && &entry.target == target
                        && entry.symbol.line == selected.line
                        && entry.source == selected.source
                })
    }

    fn refresh_project_symbol_search(&mut self, message: &str, effects: &mut Vec<Effect>) {
        let Some(project) = self.git.as_ref().and_then(|git| git.project.as_ref()) else {
            return;
        };
        let side = project.side;
        let targets = project.files.clone();
        let filter = self.pages.current_filter().cloned();
        self.pages.close(false);
        self.pages.open_project_symbols(side, targets);
        self.pages.filter(filter);
        effects.push(Effect::Notice(format!(
            "{message}. Symbol results refreshed; select again"
        )));
    }

    pub(super) fn receive_git_project_symbol(
        &mut self,
        request: ComparisonRequest,
        revision: u64,
        selected: SymbolSelection,
        outcome: GitComparisonOutcome,
        effects: &mut Vec<Effect>,
        workspace: &str,
    ) {
        if !self.still_selects_symbol(request.side, &request.target, selected) {
            return;
        }
        if !self
            .git
            .as_ref()
            .and_then(|git| git.project.as_ref())
            .is_some_and(|project| {
                project.revision == revision
                    && request.view_id == Some(project.view_id)
                    && project.side == request.side
                    && project.files.contains(&request.target)
            })
        {
            self.refresh_project_symbol_search("The Project Diff has changed", effects);
            return;
        }
        let (document, version) = match outcome {
            GitComparisonOutcome::Symbol { document, version } => (document, version),
            GitComparisonOutcome::Unavailable(reason) => {
                self.refresh_project_symbol_search(comparison_message(&reason), effects);
                return;
            }
            GitComparisonOutcome::Document(_) => {
                self.refresh_project_symbol_search("The symbol's source was not verified", effects);
                return;
            }
        };
        let jump = PendingSymbolJump {
            selected,
            target: request.target.clone(),
            version,
            buffer: document.buffer_id,
            revision,
        };
        self.finish_git_project_read(
            request,
            revision,
            Instant::now() + LOADING_DELAY,
            GitComparisonOutcome::Document(document),
            workspace,
        );
        self.git
            .as_mut()
            .unwrap()
            .project
            .as_mut()
            .unwrap()
            .pending_symbol = Some(jump);
        self.finish_git_project_symbol(effects);
    }

    pub(in crate::workbench) fn finish_git_project_symbol(&mut self, effects: &mut Vec<Effect>) {
        let Some(project) = self.git.as_mut().and_then(|git| git.project.as_mut()) else {
            return;
        };
        let Some(jump) = project.pending_symbol.take() else {
            return;
        };
        let side = project.side;
        if !self.still_selects_symbol(side, &jump.target, jump.selected) {
            return;
        }
        let project = self.git.as_mut().unwrap().project.as_mut().unwrap();
        let Some(file) = project
            .files
            .iter()
            .position(|target| target == &jump.target)
            .filter(|&file| {
                project.revision == jump.revision
                    && project
                        .editor(file)
                        .is_some_and(|editor| editor.pane.buffer_id == jump.buffer)
            })
        else {
            self.refresh_project_symbol_search("The Project Diff has changed", effects);
            return;
        };
        let Some(version) = self
            .documents
            .synchronized_version(jump.buffer)
            .filter(|&version| version >= jump.version)
        else {
            project.pending_symbol = Some(jump);
            return;
        };
        if version != jump.version {
            self.refresh_project_symbol_search(
                "The source has changed since the symbol search",
                effects,
            );
            return;
        }
        let layout = project.effective_layout();
        project.editor_mut(file).unwrap().goto_section_source_line(
            &mut self.documents,
            layout,
            jump.selected.line,
        );
        project.jump(file);
        project.enter_row = None;
        self.pages.close(false);
        self.focus_git_project_editor();
        self.sync_git_project_sidebar();
        self.activate_git_project();
    }

    pub(in crate::workbench) fn update_git_project(&mut self, state: &SessionSnapshot) {
        let Some(git) = &mut self.git else {
            return;
        };
        if !git.project_requested {
            return;
        }
        let Some((side, targets)) = git.pages.git_sidebar_items() else {
            return;
        };
        let mut previous = self.panes.as_ref().map(DocumentPanes::active);
        if git.project.is_none()
            && let Some(comparison) = git.comparison.take()
        {
            if comparison
                .target()
                .is_some_and(|(side, _)| side == DiffSide::Staged)
            {
                previous = git.previous.take().or(previous);
            }
            git.query = ComparisonQuery::Idle;
        }
        let project = git.project.get_or_insert_with(|| {
            let view = previous.map_or_else(
                || host_view(state).map_or(1, |host| host.view_id),
                |pane| pane.view_id,
            );
            ProjectDiff::new(previous, view, side)
        });
        let primary = git.pages.primary_item();
        let same_side = side == project.side;
        let old_active = project.files.get(project.active).cloned();
        project.update_files(side, targets, primary);
        if same_side
            && old_active.as_ref() == project.files.get(project.active)
            && let Some(file) = primary.and_then(|id| project.find(id))
            && file != project.active
        {
            project.jump(file);
        }
        self.activate_git_project();
        self.read_git_project(ProjectRead::Active);
    }

    pub(super) fn jump_git_project(&mut self, state: &SessionSnapshot) {
        let git = self.git.as_mut().unwrap();
        let Some(project) = &mut git.project else {
            git.project_requested = true;
            self.update_git_project(state);
            return;
        };
        let Some(file) = git.pages.primary_item().and_then(|id| project.find(id)) else {
            return;
        };
        if file != project.active {
            project.jump(file);
            self.activate_git_project();
            self.read_git_project(ProjectRead::Active);
        }
    }

    pub(super) fn read_git_project(&mut self, scope: ProjectRead) {
        let Some(git) = &mut self.git else {
            return;
        };
        let Some(project) = &git.project else {
            return;
        };
        if matches!(&git.query, ComparisonQuery::Reading(request)
            if matches!(request.intent, ComparisonIntent::Symbol { .. }))
        {
            return;
        }
        let target = match scope {
            ProjectRead::Active => project.needed(project.active),
            ProjectRead::Hunk => project
                .hunk_jump
                .as_ref()
                .and_then(|jump| project.needed(jump.file)),
            ProjectRead::Viewport if matches!(git.query, ComparisonQuery::Idle) => {
                project.viewport_read(&self.documents)
            }
            ProjectRead::Viewport => return,
        };
        let Some(target) = target else {
            return;
        };
        let side = project.side;
        let revision = project.revision;
        if let ComparisonQuery::Reading(request) | ComparisonQuery::Invalidated(request) =
            &git.query
        {
            let same = request.side == side
                && request.target == target
                && matches!(request.intent, ComparisonIntent::Project { revision: current, .. } if current == revision);
            if same {
                return;
            }
        }
        let loading_deadline = Instant::now() + LOADING_DELAY;
        if matches!(scope, ProjectRead::Viewport) {
            // A read started after rendering may become visible without incoming events.
            self.statuslines.wake_at(loading_deadline);
        }
        git.read_comparison(ComparisonRequest {
            view_id: Some(project.view_id),
            side,
            target,
            intent: ComparisonIntent::Project {
                revision,
                loading_deadline,
            },
        });
    }

    pub(super) fn sync_git_project_sidebar(&mut self) {
        let Some(git) = &mut self.git else {
            return;
        };
        if let Some(id) = git.project.as_ref().and_then(ProjectDiff::selection) {
            git.pages.select_git_sidebar_item(&id);
        }
    }

    pub(in crate::workbench) fn activate_git_project(&mut self) {
        let Some(git) = &mut self.git else {
            return;
        };
        let Some(project) = &mut git.project else {
            return;
        };
        project.enter(&mut self.documents);
        let Some(editor) = project.active_editor() else {
            return;
        };
        let pane = editor.pane;
        self.panes
            .get_or_insert_with(|| DocumentPanes::new(pane.view_id, pane.buffer_id))
            .set_buffer(pane.view_id, pane.buffer_id);
        if let Some(pages) = self.pages_mut(pane.view_id) {
            pages.set_source_buffer(Some(pane.buffer_id));
        }
    }

    pub(super) fn finish_git_project_read(
        &mut self,
        request: ComparisonRequest,
        revision: u64,
        loading_deadline: Instant,
        outcome: GitComparisonOutcome,
        workspace: &str,
    ) {
        let git = self.git.as_ref().unwrap();
        let Some(_) = git.project.as_ref().filter(|project| {
            project.revision == revision && request.view_id == Some(project.view_id)
        }) else {
            return;
        };
        let comparison_lines = match &outcome {
            GitComparisonOutcome::Document(document) => match &document.comparison {
                GitComparison::Unstaged { target, baseline } => Some(self.publish_git_worktree(
                    workspace,
                    document.buffer_id,
                    &target.path,
                    baseline,
                )),
                _ => None,
            },
            _ => None,
        };
        let project = self.git.as_mut().unwrap().project.as_mut().unwrap();
        let key = (request.side, request.target);
        let active = project.key(project.active).as_ref() == Some(&key);
        let mut content = match outcome {
            GitComparisonOutcome::Unavailable(reason) => Err(reason),
            GitComparisonOutcome::Document(document) => {
                let pane = DocumentPane {
                    buffer_id: document.buffer_id,
                    view_id: project.view_id,
                };
                self.documents.open(pane.buffer_id);
                if let Some(mut editor) = project
                    .sections
                    .remove(&key)
                    .and_then(|cache| cache.content.ok())
                {
                    if document.comparison.is_temporary()
                        && editor.pane.buffer_id != pane.buffer_id
                        && let Some(position) = self
                            .documents
                            .view_state(editor.pane.buffer_id, pane.view_id)
                    {
                        self.positions
                            .insert((pane.buffer_id, pane.view_id), position);
                    }
                    editor.update_comparison(pane, document.comparison);
                    Ok(editor)
                } else {
                    Ok(DiffEditor::comparison(pane, document.comparison))
                }
            }
            GitComparisonOutcome::Symbol { .. } => return,
        };
        if let Ok(editor) = &mut content {
            editor.sync_section_fold_default(project.folds_open);
            if let Some(lines) = comparison_lines {
                editor.share_comparison_lines(lines);
            }
        }
        project.sections.insert(
            key,
            CachedSection {
                revision,
                loading_deadline,
                content,
            },
        );
        if active {
            self.activate_git_project();
        }
    }

    pub(super) fn git_project_mouse(
        &mut self,
        event: &MouseEvent,
        scroll_lines: usize,
    ) -> Result<bool> {
        let Some(project) = self.git.as_mut().and_then(|git| git.project.as_mut()) else {
            return Ok(false);
        };
        let view_id = project.view_id;
        if (self
            .active_pane()
            .is_some_and(|pane| pane.view_id == view_id)
            && self.pages.scope().is_some())
            || self
                .other_pages
                .get(&view_id)
                .is_some_and(|pages| pages.scope().is_some())
        {
            return Ok(false);
        }
        let project = self.git.as_mut().unwrap().project.as_mut().unwrap();
        if !project.mouse(event, scroll_lines, &mut self.documents)? {
            return Ok(false);
        }
        self.sync_git_project_sidebar();
        self.activate_git_project();
        self.read_git_project(ProjectRead::Active);
        if matches!(event.kind, MouseKind::Press | MouseKind::DoubleClick) {
            self.focus_git_sidebar(false);
            self.focus_pane(view_id);
        }
        Ok(true)
    }

    pub(super) fn render_git_project(
        &mut self,
        frame: &mut Frame,
        area: PreviewArea,
        focused: bool,
        state: &SessionSnapshot,
    ) {
        let active_pane = self.active_pane();
        let prefetch = !self.terminal_unfocused && !self.modal_input_active();
        let git = self.git.as_mut().unwrap();
        let project = git.project.as_mut().unwrap();
        let view_id = project.view_id;
        let config = self.editor.catalog().map(|catalog| &catalog.status);
        let loading = SectionLoading {
            text: loading_text(
                config,
                config.and_then(|config| config.view_options.get("diff")),
            ),
            comparison: match &git.query {
                ComparisonQuery::Reading(request)
                    if request.view_id == Some(view_id) && request.side == project.side =>
                {
                    match request.intent {
                        ComparisonIntent::Project {
                            revision,
                            loading_deadline,
                        } if revision == project.revision => {
                            Some((&request.target, loading_deadline))
                        }
                        _ => None,
                    }
                }
                _ => None,
            },
        };
        project.render(
            frame,
            area,
            &mut self.documents,
            focused,
            &loading,
            &mut self.statuslines,
        );
        if area.height > 0
            && let Some(target) = project.files.get(project.active)
        {
            let editor = project.active_editor();
            let buffer_id = editor.map_or(0, |editor| editor.pane.buffer_id);
            let (mode, position, selection_count) =
                if let Some(text) = editor.and_then(DiffEditor::active_baseline) {
                    let view = text.view(BASELINE_VIEW);
                    (view.mode(), Some(view.cursor()), view.selection_count())
                } else {
                    (
                        self.documents.mode(buffer_id, view_id).unwrap_or("normal"),
                        self.documents.position(buffer_id, view_id),
                        self.documents
                            .selection_count(buffer_id, view_id)
                            .unwrap_or(1),
                    )
                };
            let config = self.editor.catalog().map(|catalog| &catalog.status);
            let view = state.views.iter().find(|view| view.buffer_id == buffer_id);
            let options = view
                .and_then(|view| view.options.as_ref())
                .or_else(|| config.and_then(|config| config.view_options.get("text")))
                .unwrap_or(&state.text_options);
            let content =
                position.map_or(StatusContent::None, |(row, column)| StatusContent::Text {
                    position: StatusPosition {
                        row: row + 1,
                        column: column + 1,
                    },
                    selection_count,
                    encoding: "UTF-8".into(),
                });
            let context = StatusContext {
                kind: "text".into(),
                title: target.path.clone(),
                view_id,
                buffer_id,
                active: focused,
                modified: self.documents.modified(buffer_id).unwrap_or(false),
                width: area.width,
                mode: Some(mode.into()),
                options: options.clone(),
                content,
                ..StatusContext::default()
            };
            let spans = self.statuslines.render(
                Target::Document(view_id),
                config,
                options
                    .get("statusline")
                    .and_then(Value::as_str)
                    .unwrap_or("default"),
                context,
                view.and_then(|view| view.statusline.as_ref()),
            );
            add_rows(
                frame,
                PreviewArea {
                    y: area.y + area.height - 1,
                    height: 1,
                    ..area
                },
                vec![FrameRow { spans }],
            );
        }
        if prefetch && active_pane.is_some_and(|pane| pane.view_id == view_id) {
            self.read_git_project(ProjectRead::Viewport);
        }
    }
}
