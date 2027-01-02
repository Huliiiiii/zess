use std::{
    borrow::Cow,
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::Rc,
    time::Instant,
};

use zess_plugin::{HunkMotion, ProjectDiffFoldCommand, StatusContent, StatusContext};
use zess_protocol::{
    resource::{GitComparisonDocument, ProjectChange},
    workspace_view::{self, ProjectPosition},
};
use zess_ui::{FrameRow, ScrollDirection, ScrollMode, Span, fit};

use super::*;
mod navigation;
use crate::{
    multi_buffer::{FileHeader, SectionLayout, SectionPosition, file_header},
    pages::live_diff::{
        CombinedSection, Layout, ProjectHunks, SectionSelection, SectionSource, SectionViewport,
        SourcePosition, StageTarget, ViewportAnchor, hunk_source,
    },
    statusline::{LOADING_DELAY, Statuslines, Target},
    workbench::presentation::add_rows,
};

#[derive(PartialEq)]
pub(super) struct ProjectViewport {
    path: String,
    row: usize,
    line: Option<ViewportAnchor>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SectionCursor {
    file: usize,
    continuation: usize,
    line: (SectionSource, usize),
}

enum ScrollOrigin {
    Sidebar,
    Mouse,
}

#[derive(Clone, Copy)]
enum ViewportCursor {
    Last(Option<SectionCursor>),
    Restore {
        cursor: SectionCursor,
        offset: isize,
    },
    RevealHunk,
}

impl ViewportCursor {
    const fn last(self) -> Option<SectionCursor> {
        match self {
            Self::Last(cursor) => cursor,
            Self::Restore { cursor, .. } => Some(cursor),
            Self::RevealHunk => None,
        }
    }
}

enum SectionEntry {
    FirstChange(CursorNavigation),
    Row(usize),
    Baseline(usize),
    Vertical { row: usize, column: u32 },
    SourceLine(SectionSource, usize),
    Symbol(usize, CursorNavigation),
}

type ComparisonKey = (DiffSide, DiffTarget);

#[derive(Clone, PartialEq, Eq)]
struct ProjectFile {
    path: String,
    staged: Option<DiffTarget>,
    worktree: Option<DiffTarget>,
    has_unstaged_changes: bool,
    unsaved_worktree: Option<u64>,
}

impl ProjectFile {
    const fn target(&self, side: DiffSide) -> Option<&DiffTarget> {
        match side {
            DiffSide::Staged => self.staged.as_ref(),
            DiffSide::Unstaged => self.worktree.as_ref(),
        }
    }

    const fn combines_sources(&self) -> bool {
        self.staged.is_some() && self.worktree.is_some()
    }

    fn editor<'a>(
        &self,
        side: DiffSide,
        sections: &'a HashMap<ComparisonKey, DiffEditor>,
    ) -> Option<&'a DiffEditor> {
        sections.get(&(side, self.target(side)?.clone()))
    }
}

struct PendingComparison {
    key: ComparisonKey,
    revision: u64,
}

struct CachedSection {
    revision: u64,
    loading_deadline: Instant,
    content: Result<GitComparisonDocument, GitComparisonUnavailable>,
    lines: Option<ComparisonLines>,
}

impl CachedSection {
    fn message(
        &self,
        revision: u64,
        documents: &Documents,
        statuslines: &mut Statuslines,
        loading: &str,
        width: usize,
    ) -> Option<FrameRow> {
        let (text, style) = match &self.content {
            Ok(document) => {
                let show_loading = self.revision == revision
                    && !loading.is_empty()
                    && documents.is_waiting_for_document(document.buffer_id)
                    && statuslines.show_loading_at(self.loading_deadline);
                show_loading.then_some((loading, "status"))?
            }
            Err(error) => (comparison_message(error), "error"),
        };
        Some(FrameRow {
            spans: vec![Span {
                text: fit(text, width),
                style: style.into(),
                base_style: None,
            }],
        })
    }
}

#[derive(Clone, Copy)]
pub(super) enum ProjectRead {
    Active,
    Viewport,
    Hunk,
    Selection,
}

struct PendingSymbolJump {
    selected: SymbolSelection,
    target: DiffTarget,
    side: DiffSide,
    version: u64,
    buffer: u64,
    revision: u64,
}

enum HunkJumpKind {
    Motion {
        sidebar: bool,
        navigation: CursorNavigation,
    },
    Stage {
        pending: Vec<PatchSource>,
    },
}

impl HunkJumpKind {
    fn awaiting_patch(&self) -> bool {
        matches!(self, Self::Stage { pending } if !pending.is_empty())
    }
}

enum HunkSection<'a> {
    Pending,
    Unavailable,
    Filtered,
    Ready(&'a DiffEditor),
}

enum HunkDestination {
    Motion(zess_git::LineChange),
    Stage(StageTarget),
}

struct HunkJump {
    kind: HunkJumpKind,
    motion: HunkMotion,
    file: usize,
    baseline: bool,
    cursor: Option<(SectionSource, usize)>,
    remaining: usize,
    destination: Option<(usize, HunkDestination)>,
}

#[derive(Clone, Copy)]
struct SelectionPoint {
    file: usize,
    source: SectionSource,
    offset: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SourceRevision {
    buffer: u64,
    version: u64,
    baseline: u64,
}

#[derive(Clone, Copy)]
struct SelectionAnchor {
    point: SelectionPoint,
    split_side: Option<SectionSource>,
    revision: SourceRevision,
}

struct ProjectSelection {
    mode: zess_text::TextMode,
    anchor: SelectionPoint,
    split_side: Option<SectionSource>,
    head: SelectionPoint,
    sources: HashMap<usize, SourceRevision>,
    register: Option<char>,
}

impl ProjectSelection {
    fn new(anchor: SelectionAnchor, head: SelectionPoint, mode: zess_text::TextMode) -> Self {
        Self {
            mode,
            anchor: anchor.point,
            split_side: anchor.split_side,
            head,
            sources: HashMap::from([(anchor.point.file, anchor.revision)]),
            register: None,
        }
    }

    const fn layout(&self) -> Layout {
        if self.split_side.is_some() {
            Layout::Split
        } else {
            Layout::Unified
        }
    }

    fn bounds(&self) -> (SelectionPoint, SelectionPoint) {
        let anchor = self.anchor;
        if (anchor.file, anchor.offset) <= (self.head.file, self.head.offset) {
            (anchor, self.head)
        } else {
            (self.head, anchor)
        }
    }
}

#[derive(Default)]
pub(super) struct GitChanges {
    files: Rc<[ProjectFile]>,
    sections: HashMap<ComparisonKey, CachedSection>,
    next_request_id: u64,
    pending: HashMap<u64, PendingComparison>,
    path_revisions: HashMap<String, u64>,
    revision: u64,
    default_revision: u64,
}

impl GitChanges {
    fn files_from_sidebar(
        &self,
        items: zess_plugin::git_tree::SidebarItems,
        documents: &Documents,
    ) -> Vec<ProjectFile> {
        let mut staged: HashMap<_, _> = items
            .staged
            .into_iter()
            .map(|target| (target.path.clone(), target))
            .collect();
        let mut worktree: HashMap<_, _> = items
            .unstaged
            .into_iter()
            .map(|target| (target.path.clone(), (target, true)))
            .collect();
        for target in items.staged_worktree {
            worktree.insert(target.path.clone(), (target, false));
        }
        let mut targets = items.targets;
        let paths = targets
            .iter()
            .map(|target| target.path.as_str())
            .collect::<HashSet<_>>();
        let mut unsaved = HashMap::new();
        let mut retained = Vec::new();
        // Keep loaded editor changes when Git's disk status loses the unstaged side.
        for (position, file) in self.files.iter().enumerate() {
            if !worktree.contains_key(&file.path)
                && let Some(target) = &file.worktree
                && let Some(section) = self.sections.get(&(DiffSide::Unstaged, target.clone()))
                && let Ok(document) = &section.content
                && documents.modified(document.buffer_id) == Some(true)
            {
                unsaved.insert(file.path.clone(), document.buffer_id);
                worktree.insert(file.path.clone(), (target.clone(), false));
                if !paths.contains(file.path.as_str()) {
                    retained.push((position, target.clone()));
                }
            }
        }
        for (position, target) in retained {
            targets.insert(position.min(targets.len()), target);
        }
        targets
            .into_iter()
            .map(|target| {
                let path = target.path;
                let (worktree, has_unstaged_changes) = match worktree.remove(&path) {
                    Some((target, changed)) => (Some(target), changed),
                    None => (None, false),
                };
                ProjectFile {
                    staged: staged.remove(&path),
                    worktree,
                    has_unstaged_changes,
                    unsaved_worktree: unsaved.remove(&path),
                    path,
                }
            })
            .collect()
    }

    fn update_files(&mut self, items: zess_plugin::git_tree::SidebarItems, documents: &Documents) {
        let files = self.files_from_sidebar(items, documents);
        if self.files.as_ref() == files {
            return;
        }
        let included = |(side, target): &ComparisonKey| {
            files.iter().any(|file| file.target(*side) == Some(target))
        };
        self.sections.retain(|key, _| included(key));
        self.pending.retain(|_, read| included(&read.key));
        self.files = files.into();
    }

    pub(super) fn clear_comparisons(&mut self) {
        self.sections.clear();
        self.pending.clear();
    }

    pub(super) fn retain_comparison_documents(&self, in_use: &mut BTreeSet<u64>) {
        in_use.extend(
            self.sections
                .values()
                .filter_map(|cache| Some(cache.content.as_ref().ok()?.buffer_id)),
        );
    }

    pub(super) fn discard_comparison_documents(&mut self, owns: &BTreeSet<u64>) {
        self.sections.retain(|_, cache| {
            !cache
                .content
                .as_ref()
                .is_ok_and(|document| owns.contains(&document.buffer_id))
        });
    }

    pub(super) fn update_baseline(
        &mut self,
        buffer: u64,
        baseline: &IndexSnapshot,
        lines: Option<&ComparisonLines>,
    ) {
        for section in self.sections.values_mut() {
            if let Ok(document) = &mut section.content
                && document.buffer_id == buffer
                && let GitComparison::Unstaged {
                    baseline: current, ..
                } = &mut document.comparison
            {
                current.clone_from(baseline);
                section.lines = lines.cloned();
            }
        }
    }

    fn revision(&self, path: &str) -> u64 {
        self.path_revisions
            .get(path)
            .copied()
            .unwrap_or(self.default_revision)
    }

    pub(super) fn reading_worktree(&self, path: &str) -> bool {
        self.pending
            .values()
            .any(|read| read.key.0 == DiffSide::Unstaged && read.key.1.path == path)
    }

    pub(super) fn invalidate(&mut self, paths: Option<&[String]>) {
        self.revision += 1;
        if let Some(paths) = paths {
            self.pending
                .retain(|_, read| !paths.contains(&read.key.1.path));
            for path in paths {
                self.path_revisions.insert(path.clone(), self.revision);
            }
        } else {
            self.pending.clear();
            self.default_revision = self.revision;
            self.path_revisions.clear();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum HunkAction {
    Stage,
    Unstage,
    Toggle,
    Restore,
}

impl HunkAction {
    fn side(self, hunks: &ProjectHunks) -> Option<DiffSide> {
        match self {
            Self::Toggle if !hunks.can_stage() => hunks.can_unstage().then_some(DiffSide::Staged),
            Self::Stage | Self::Toggle | Self::Restore => {
                hunks.can_stage().then_some(DiffSide::Unstaged)
            }
            Self::Unstage => hunks.can_unstage().then_some(DiffSide::Staged),
        }
    }

    pub(super) fn parse(name: &str) -> Option<Self> {
        match name {
            "git.diff.stage-hunk" => Some(Self::Stage),
            "git.diff.unstage-hunk" => Some(Self::Unstage),
            "diff.apply-selection" => Some(Self::Toggle),
            "git.diff.restore-hunk" => Some(Self::Restore),
            _ => None,
        }
    }
}

enum PatchOutcome {
    KeepCursor,
    Advance(Option<StageTarget>),
}

struct ProjectPatch<'a> {
    documents: Vec<(&'a DiffEditor, ProjectHunks)>,
    changes: Vec<ProjectChange>,
    outcome: PatchOutcome,
}

impl<'a> ProjectPatch<'a> {
    fn selected(git: &'a GitWorkspace, action: HunkAction, documents: &Documents) -> Result<Self> {
        let project = git.project().expect("the Project Diff owns the comparison");
        let mut patch = Self {
            documents: Vec::new(),
            changes: Vec::new(),
            outcome: match action {
                HunkAction::Stage => PatchOutcome::Advance(None),
                HunkAction::Unstage | HunkAction::Toggle | HunkAction::Restore => {
                    PatchOutcome::KeepCursor
                }
            },
        };
        let files = project.patch_files();
        let last = *files.end();
        for file in files {
            let hunks = project.selected_hunks(file, documents)?;
            if action == HunkAction::Toggle && hunks.can_stage() {
                patch.outcome = PatchOutcome::Advance(None);
            }
            if file == last
                && let PatchOutcome::Advance(target) = &mut patch.outcome
            {
                *target = project.patch_target(documents, file, &hunks);
            }
            if hunks.is_empty() {
                continue;
            }
            let entry = &project.files[file];
            ensure!(
                !git.pages.git_path_pending(&entry.path),
                "wait for Git to finish updating this file"
            );
            if let Some(editor) = entry.editor(DiffSide::Unstaged, &project.editors) {
                ensure!(
                    !documents.is_staging(editor.pane.buffer_id),
                    "wait for Git to finish staging this file"
                );
            }
            let Some(side) = action.side(&hunks) else {
                continue;
            };
            let editor = entry
                .editor(side, &project.editors)
                .context("wait for the Git comparison to finish")?;
            if side == DiffSide::Staged {
                patch.changes.push(hunks.unstage(editor, documents)?);
                continue;
            }
            if action != HunkAction::Restore && editor.is_worktree_deleted() {
                let (file_path, index, selection) = hunks.deletion(editor)?;
                patch.changes.push(ProjectChange::StageDeletion {
                    path: file_path.into(),
                    index: index.clone(),
                    selection,
                });
            } else {
                if action == HunkAction::Restore {
                    ensure!(
                        !documents.is_reloading(editor.pane.buffer_id)
                            && editor.baseline_confirmed(),
                        "wait for the Git comparison to finish"
                    );
                } else {
                    documents.check_stage(editor.pane.buffer_id)?;
                }
                patch.documents.push((editor, hunks));
            }
        }

        if action == HunkAction::Toggle {
            ensure!(
                !patch.documents.is_empty() || !patch.changes.is_empty(),
                "select a Git change"
            );
        }
        Ok(patch)
    }
}

pub(super) fn restore_project_hunk(
    hunks: &ProjectHunks,
    editor: &DiffEditor,
    documents: &mut Documents,
    subscription_id: Option<u64>,
    effects: &mut Vec<Effect>,
) -> Result<()> {
    if editor.is_worktree_deleted() {
        let (path, index, selection) = hunks.deletion(editor)?;
        effects.push(Effect::Command(CommandAction::RestoreWorktreeDeletion {
            subscription_id: subscription_id.context("Git sidebar is disconnected")?,
            path: path.into(),
            index: index.clone(),
            selection,
        }));
    } else {
        hunks.restore(editor, documents)?;
    }
    Ok(())
}

pub(super) fn project_change_command(
    subscription_id: u64,
    mut changes: Vec<ProjectChange>,
) -> CommandAction {
    if changes.len() == 1 {
        match changes.pop().unwrap() {
            ProjectChange::Patch(request) => {
                return CommandAction::ApplyPagePatch {
                    subscription_id,
                    request,
                };
            }
            ProjectChange::StageDeletion {
                path,
                index,
                selection,
            } => {
                return CommandAction::StageWorktreeDeletion {
                    subscription_id,
                    path,
                    index,
                    selection,
                };
            }
            change @ ProjectChange::Unstage { .. } => changes.push(change),
        }
    }
    CommandAction::ApplyProjectChanges {
        subscription_id,
        changes,
    }
}

pub(in crate::workbench) struct GitFilterSelection {
    layer: Option<u64>,
    item: Option<String>,
}

pub(super) struct ProjectDiff {
    pub(super) view_id: u64,
    pub(super) visible: bool,
    changes: Rc<RefCell<GitChanges>>,
    files: Rc<[ProjectFile]>,
    explicit_comparison: Option<(String, DiffSide)>,
    editors: HashMap<ComparisonKey, DiffEditor>,
    retained: HashMap<String, DiffEditor>,
    combined: HashMap<String, CombinedSection>,
    saved_sections: BTreeMap<String, workspace_view::SectionPosition>,
    saved_documents: BTreeMap<u64, workspace_view::DocumentViewState>,
    pub(super) previous: Option<DocumentPane>,
    active: usize,
    top: SectionPosition,
    top_line: Option<SourcePosition>,
    direction: ScrollDirection,
    layout: Layout,
    folds_open: bool,
    area: Option<PreviewArea>,
    // The cursor can stay away from the viewport while scrolling from the sidebar or with the mouse wheel.
    cursor: ViewportCursor,
    enter_row: Option<SectionEntry>,
    pending_symbol: Option<PendingSymbolJump>,
    hunk_jump: Option<HunkJump>,
    navigation: Option<navigation::PendingMotion>,
    drag: Option<SelectionAnchor>,
    text_selection: Option<ProjectSelection>,
    selection_cancelled: bool,
}

impl ProjectDiff {
    pub(super) fn covers_staged_hunks(
        &self,
        patch: &zess_protocol::resource::PagePatch,
    ) -> Option<bool> {
        self.editors
            .get(&(DiffSide::Staged, patch.target.clone()))?
            .covers_staged_hunks(patch)
    }

    pub(super) fn new(
        previous: Option<DocumentPane>,
        view_id: u64,
        changes: &Rc<RefCell<GitChanges>>,
        primary: Option<&str>,
    ) -> Self {
        let data = changes.borrow();
        let mut project = Self {
            previous,
            view_id,
            visible: true,
            changes: Rc::clone(changes),
            files: Rc::clone(&data.files),
            explicit_comparison: None,
            editors: HashMap::new(),
            retained: HashMap::new(),
            combined: HashMap::new(),
            saved_sections: BTreeMap::new(),
            saved_documents: BTreeMap::new(),
            active: 0,
            top: SectionPosition::default(),
            top_line: None,
            direction: ScrollDirection::Down,
            layout: Layout::default(),
            folds_open: false,
            area: None,
            cursor: ViewportCursor::Last(None),
            enter_row: None,
            pending_symbol: None,
            hunk_jump: None,
            navigation: None,
            drag: None,
            text_selection: None,
            selection_cancelled: false,
        };
        if let Some(file) = primary.and_then(|id| project.find(id)) {
            project.jump(file);
        }
        for (key, section) in &data.sections {
            project.update_editor(key, section);
        }
        project
    }

    fn update_editor(&mut self, key: &ComparisonKey, section: &CachedSection) {
        let Ok(document) = &section.content else {
            self.editors.remove(key);
            return;
        };
        let pane = DocumentPane {
            buffer_id: document.buffer_id,
            view_id: self.view_id,
        };
        let editor = match self.editors.entry(key.clone()) {
            std::collections::hash_map::Entry::Occupied(entry) => {
                let editor = entry.into_mut();
                editor.update_comparison(pane, document.comparison.clone());
                editor
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(DiffEditor::comparison(pane, document.comparison.clone()))
            }
        };
        editor.sync_section_fold_default(self.folds_open);
        if let Some(lines) = &section.lines {
            editor.share_comparison_lines(lines.clone());
        }
    }

    pub(super) fn has_files(&self) -> bool {
        !self.files.is_empty()
    }

    pub(super) fn position(&self, documents: &Documents, buffers: &[u64]) -> ProjectPosition {
        let point = |point: SelectionPoint| workspace_view::ProjectPoint {
            path: self.files[point.file].path.clone(),
            baseline: point.source == SectionSource::Baseline,
            offset: point.offset,
        };
        let selection =
            self.text_selection
                .as_ref()
                .map(|selection| workspace_view::ProjectSelection {
                    anchor: point(selection.anchor),
                    head: point(selection.head),
                    split_side: selection.split_side,
                });
        let mut sections = self.saved_sections.clone();
        for (index, file) in self.files.iter().enumerate() {
            if let Some(editor) = self.editor(index) {
                sections
                    .entry(file.path.clone())
                    .or_insert_with(|| editor.section_position(documents));
            }
        }
        ProjectPosition {
            active_path: self.files[self.active].path.clone(),
            top_path: self.files[self.top.file].path.clone(),
            top_row: self.top.row,
            split: self.layout == Layout::Split,
            documents: buffers
                .iter()
                .filter_map(|&id| {
                    Some((
                        id,
                        self.saved_documents
                            .get(&id)
                            .cloned()
                            .or_else(|| documents.view_state(id, self.view_id))?,
                    ))
                })
                .collect(),
            editor: Box::new(workspace_view::ProjectEditorPosition {
                explicit_comparison: self.explicit_comparison.clone(),
                selection,
                folds_open: self.folds_open,
                sections,
                cursor: self
                    .cursor
                    .last()
                    .map(|cursor| (cursor.line.0 == SectionSource::Baseline, cursor.line.1)),
                top_line: self
                    .top_line
                    .map(|point| (point.source == SectionSource::Baseline, point.line)),
            }),
        }
    }

    pub(super) fn restore_position(
        &mut self,
        position: &ProjectPosition,
        documents: &mut Documents,
    ) {
        if position.active_path.is_empty() {
            return;
        }
        self.layout = if position.split {
            Layout::Split
        } else {
            Layout::Unified
        };
        let Some(active) = self.file(&position.active_path) else {
            return;
        };
        self.active = active;
        self.top = SectionPosition {
            file: self.file(&position.top_path).unwrap_or(active),
            row: position.top_row,
        };
        let saved = &position.editor;
        self.folds_open = saved.folds_open;
        for editor in self.editors.values_mut() {
            editor.sync_section_fold_default(self.folds_open);
        }
        self.explicit_comparison = saved.explicit_comparison.clone().filter(|(path, _)| {
            self.file(path)
                .is_some_and(|index| self.files[index].combines_sources())
        });
        self.top_line = saved
            .top_line
            .map(|(baseline, row)| SourcePosition::line(Self::hunk_source(baseline), row));
        self.cursor = ViewportCursor::Last(saved.cursor.map(|(baseline, row)| SectionCursor {
            file: active,
            continuation: 0,
            line: (Self::hunk_source(baseline), row),
        }));
        self.enter_row = None;
        let point = |point: &workspace_view::ProjectPoint| {
            Some(SelectionPoint {
                file: self.file(&point.path)?,
                source: Self::hunk_source(point.baseline),
                offset: point.offset,
            })
        };
        self.text_selection = saved.selection.as_ref().and_then(|selection| {
            Some(ProjectSelection {
                mode: zess_text::TextMode::Select,
                anchor: point(&selection.anchor)?,
                head: point(&selection.head)?,
                split_side: selection.split_side,
                sources: HashMap::new(),
                register: None,
            })
        });
        self.drag = None;
        self.saved_documents.clone_from(&position.documents);
        self.saved_sections.clone_from(&position.editor.sections);
        self.poll(documents, false);
    }

    fn restore_sections(&mut self, documents: &mut Documents) {
        self.saved_documents.retain(|&id, saved| {
            if !documents.contains(id) {
                return true;
            }
            documents
                .restore_deferred_view(id, self.view_id, saved.clone())
                .expect("the saved position belongs to a loaded comparison");
            false
        });
        for (path, position) in std::mem::take(&mut self.saved_sections) {
            let Some(file) = self.file(&path) else {
                continue;
            };
            if self.awaiting_combined_section(file) {
                self.saved_sections.insert(path, position);
                continue;
            }
            if let Some(editor) = self
                .editor_mut(file)
                .filter(|editor| editor.section_layout_ready(documents))
            {
                editor.restore_section_position(position, documents);
            } else {
                self.saved_sections.insert(path, position);
            }
        }
    }

    pub(super) fn move_to_view(&mut self, view: u64, documents: &mut Documents) {
        if self.view_id == view {
            return;
        }
        for editor in self
            .editors
            .values_mut()
            .chain(self.retained.values_mut())
            .chain(
                self.combined
                    .values_mut()
                    .map(|section| &mut section.editor),
            )
        {
            documents.move_view(editor.pane.buffer_id, self.view_id, view);
            editor.move_to_view(view);
        }
        self.view_id = view;
    }

    fn file(&self, path: &str) -> Option<usize> {
        self.files.iter().position(|file| file.path == path)
    }

    fn find(&self, id: &str) -> Option<usize> {
        self.file(id.strip_prefix("file:")?)
    }

    fn selection(&self) -> Option<String> {
        Some(format!("file:{}", self.files.get(self.active)?.path))
    }

    fn revision(&self, path: &str) -> u64 {
        self.changes.borrow().revision(path)
    }

    fn explicit_side(&self, file: &ProjectFile) -> Option<DiffSide> {
        let (path, side) = self.explicit_comparison.as_ref()?;
        (path == &file.path).then_some(*side)
    }

    fn comparison_title<'a>(&self, file: &'a ProjectFile) -> Cow<'a, str> {
        match self.explicit_side(file) {
            Some(DiffSide::Staged) => format!("[Staged] {}", file.path).into(),
            Some(DiffSide::Unstaged) => format!("[Unstaged] {}", file.path).into(),
            None => Cow::Borrowed(&file.path),
        }
    }

    fn key(&self, file: usize) -> Option<ComparisonKey> {
        let file = self.files.get(file)?;
        let side = self.explicit_side(file).unwrap_or_else(|| {
            if file.worktree.is_some() {
                DiffSide::Unstaged
            } else {
                DiffSide::Staged
            }
        });
        Some((side, file.target(side)?.clone()))
    }

    fn symbol_targets(&self) -> Vec<ComparisonKey> {
        (0..self.files.len())
            .filter_map(|file| self.key(file))
            .collect()
    }

    fn includes(&self, side: DiffSide, target: &DiffTarget) -> bool {
        self.file(&target.path)
            .is_some_and(|file| self.files[file].target(side) == Some(target))
    }

    fn combined_path(&self, file: usize) -> Option<&str> {
        let file = self.files.get(file)?;
        (self.explicit_side(file).is_none()
            && (file.combines_sources() || self.combined.contains_key(&file.path)))
        .then_some(&file.path)
    }

    fn awaiting_combined_section(&self, file: usize) -> bool {
        self.combined_path(file)
            .is_some_and(|path| !self.combined.contains_key(path))
    }

    fn computing_combined_section(&self, file: usize) -> bool {
        self.awaiting_combined_section(file)
            && [DiffSide::Staged, DiffSide::Unstaged]
                .into_iter()
                .all(|side| self.files[file].editor(side, &self.editors).is_some())
    }

    fn retained(&self, file: usize) -> bool {
        self.files
            .get(file)
            .is_some_and(|file| self.retained.contains_key(&file.path))
    }

    fn combined_editor(&self, file: usize) -> Option<&DiffEditor> {
        let path = self.combined_path(file)?;
        Some(&self.combined.get(path)?.editor)
    }

    fn unavailable(&self, key: &ComparisonKey) -> bool {
        self.changes
            .borrow()
            .sections
            .get(key)
            .is_some_and(|cached| {
                cached.revision == self.revision(&key.1.path) && cached.content.is_err()
            })
    }

    fn visible_key(&self, file: usize) -> Option<ComparisonKey> {
        if self.awaiting_combined_section(file)
            && let Some(target) = self.files[file].staged.as_ref()
        {
            let key = (DiffSide::Staged, target.clone());
            if self.unavailable(&key) {
                return Some(key);
            }
        }
        self.key(file)
    }

    fn displayed_comparison_key(&self, file: usize) -> Option<ComparisonKey> {
        if self.retained(file) || self.combined_editor(file).is_some() {
            return None;
        }
        self.visible_key(file)
    }

    fn editor(&self, file: usize) -> Option<&DiffEditor> {
        self.retained
            .get(&self.files.get(file)?.path)
            .or_else(|| self.combined_editor(file))
            .or_else(|| self.editors.get(&self.visible_key(file)?))
    }

    fn editor_mut(&mut self, file: usize) -> Option<&mut DiffEditor> {
        if self.retained(file) {
            return self.retained.get_mut(&self.files[file].path);
        }
        if let Some(path) = self.combined_path(file).map(str::to_owned)
            && let Some(combined) = self.combined.get_mut(&path)
        {
            return Some(&mut combined.editor);
        }
        self.editors.get_mut(&self.visible_key(file)?)
    }

    fn toggle_comparison(&mut self, side: DiffSide, documents: &mut Documents) -> Result<()> {
        anyhow::ensure!(
            !self.has_text_selection(),
            "press Escape to clear the Project Diff selection before switching comparisons"
        );
        let file = self
            .files
            .get(self.active)
            .context("no file in the Project Diff")?;
        anyhow::ensure!(
            file.combines_sources(),
            "the current file has only one Git comparison"
        );
        let explicit = if self.explicit_side(file) == Some(side) {
            None
        } else {
            Some((file.path.clone(), side))
        };
        let previous_side = self.explicit_side(file);
        let next_side = explicit.as_ref().map(|(_, side)| *side);
        if previous_side == Some(DiffSide::Staged)
            && next_side.is_none()
            && let Some(editor) = self.active_editor()
            && let Ok((SectionSource::Baseline, line)) = editor.cursor_source_line(documents)
        {
            self.enter_row = Some(SectionEntry::SourceLine(SectionSource::Baseline, line));
        } else if let Some(editor) = self.active_editor()
            && let Ok(mut line) = editor.source_line(documents)
        {
            if let Some(unstaged) = file.editor(DiffSide::Unstaged, &self.editors) {
                if previous_side == Some(DiffSide::Staged) {
                    line = unstaged.map_section_line(SectionSource::Baseline, line, documents);
                } else if next_side == Some(DiffSide::Staged) {
                    line = unstaged.map_section_line(SectionSource::Current, line, documents);
                }
            }
            self.enter_row = Some(SectionEntry::SourceLine(SectionSource::Current, line));
        }
        if let Some(editor) = self.active_editor_mut()
            && editor.has_selection(documents)
            && let Some((source, offset)) = editor.section_point(documents)
        {
            editor.set_section_selection(
                documents,
                source,
                offset,
                offset,
                zess_text::TextMode::Normal,
            );
        }
        self.drag = None;
        self.cancel_hunk_jump();
        self.explicit_comparison = explicit;
        Ok(())
    }

    const fn hunk_source(baseline: bool) -> SectionSource {
        if baseline {
            SectionSource::Baseline
        } else {
            SectionSource::Current
        }
    }

    fn selected_files(&self) -> std::ops::RangeInclusive<usize> {
        if let Some(selection) = &self.text_selection {
            let (start, end) = selection.bounds();
            start.file..=end.file
        } else {
            self.active..=self.active
        }
    }

    fn patch_files(&self) -> std::ops::RangeInclusive<usize> {
        if self
            .text_selection
            .as_ref()
            .is_some_and(|selection| selection.mode == zess_text::TextMode::Select)
        {
            self.selected_files()
        } else {
            self.active..=self.active
        }
    }

    fn patch_section(&self, file: usize, documents: &Documents) -> HunkSection<'_> {
        if self
            .visible_key(file)
            .is_some_and(|key| self.unavailable(&key))
        {
            return HunkSection::Unavailable;
        }
        if !self.section_fresh(file) {
            return HunkSection::Pending;
        }
        let Some(editor) = self.editor(file) else {
            return HunkSection::Unavailable;
        };
        if !editor.section_layout_ready(documents) {
            return HunkSection::Pending;
        }
        if let Some(path) = self.combined_path(file) {
            if !self.combined[path].shares_patch_rows() {
                return HunkSection::Filtered;
            }
            for side in [DiffSide::Staged, DiffSide::Unstaged] {
                if !self.files[file]
                    .editor(side, &self.editors)
                    .is_some_and(|source| source.section_layout_ready(documents))
                {
                    return HunkSection::Pending;
                }
            }
        }
        HunkSection::Ready(editor)
    }

    fn selected_hunks(&self, file: usize, documents: &Documents) -> Result<ProjectHunks> {
        let editor = match self.patch_section(file, documents) {
            HunkSection::Ready(editor) => editor,
            HunkSection::Filtered => anyhow::bail!(
                "Git filters changed the line layout; select changes in the individual comparison"
            ),
            HunkSection::Pending => anyhow::bail!("wait for the Git comparison to finish"),
            HunkSection::Unavailable => anyhow::bail!("Git comparison unavailable"),
        };
        let selection = if self
            .text_selection
            .as_ref()
            .is_some_and(|selection| selection.mode == zess_text::TextMode::Select)
        {
            Some(
                self.section_selection(file, documents)
                    .context("wait for the selected comparison to finish")?,
            )
        } else {
            None
        };
        editor.project_selection(documents, selection.as_ref())
    }

    pub(super) fn selection_side(&self, documents: &Documents) -> Option<DiffSide> {
        let hunks = self.selected_hunks(self.active, documents).ok()?;
        HunkAction::Toggle.side(&hunks)
    }

    pub(super) fn cursor_hunk(&self, documents: &Documents) -> Option<CursorHunk> {
        let mut can_stage = false;
        let mut can_unstage = false;
        for file in self.patch_files() {
            let hunks = self.selected_hunks(file, documents).ok()?;
            can_stage |= hunks.can_stage();
            can_unstage |= hunks.can_unstage();
            if can_stage && can_unstage {
                return Some(CursorHunk::Overlap);
            }
        }
        if can_stage {
            Some(CursorHunk::Exact(DiffSide::Unstaged))
        } else {
            can_unstage.then_some(CursorHunk::Exact(DiffSide::Staged))
        }
    }

    fn source_revision(&self, file: usize, documents: &Documents) -> Option<SourceRevision> {
        let editor = self.editor(file)?;
        let text = documents.text(editor.pane.buffer_id)?;
        Some(SourceRevision {
            buffer: editor.pane.buffer_id,
            version: text.version(),
            baseline: editor
                .section_source(documents, SectionSource::Baseline)?
                .version(),
        })
    }

    fn invalidate_selection(&mut self) {
        self.drag = None;
        self.selection_cancelled |= self.text_selection.take().is_some();
    }

    fn update_selection_sources(&mut self, documents: &Documents) -> bool {
        let Some(mut selection) = self.text_selection.take() else {
            return false;
        };
        for point in [&mut selection.anchor, &mut selection.head] {
            if !selection.sources.contains_key(&point.file)
                && !self.awaiting_combined_section(point.file)
                && let Some(text) = self
                    .editor(point.file)
                    .and_then(|editor| editor.section_source(documents, point.source))
            {
                point.offset = point.offset.min(text.rope().len_chars());
            }
        }
        let (start, end) = selection.bounds();
        selection
            .sources
            .retain(|file, _| (start.file..=end.file).contains(file));
        for file in start.file..=end.file {
            if self.awaiting_combined_section(file) {
                continue;
            }
            let revision = self.source_revision(file, documents);
            if let Some(previous) = selection.sources.get(&file) {
                if Some(*previous) != revision {
                    self.drag = None;
                    self.selection_cancelled = true;
                    return true;
                }
            } else if let Some(revision) = revision {
                selection.sources.insert(file, revision);
            }
        }
        self.text_selection = Some(selection);
        false
    }

    fn next_read(&self, file: usize) -> Option<ComparisonKey> {
        self.needed(file).filter(|key| {
            !self
                .changes
                .borrow()
                .pending
                .values()
                .any(|read| &read.key == key)
        })
    }

    fn selection_read(&self) -> Option<ComparisonKey> {
        let selection = self.text_selection.as_ref()?;
        let (start, end) = selection.bounds();
        (start.file..=end.file).find_map(|file| self.next_read(file))
    }

    pub(super) const fn has_text_selection(&self) -> bool {
        self.text_selection.is_some()
    }

    fn selection_mode(&self) -> Option<&str> {
        self.navigation
            .as_ref()
            .and_then(navigation::PendingMotion::selection_mode)
            .or_else(|| {
                self.text_selection
                    .as_ref()
                    .map(|selection| selection.mode.as_str())
            })
    }

    fn active_source(&self, documents: &Documents) -> Option<(SectionSource, usize)> {
        self.active_editor()?.section_point(documents)
    }

    fn execute_at_head(
        &mut self,
        documents: &mut Documents,
        command: TextCommand,
    ) -> Result<TextEffect> {
        let editor = self
            .active_editor_mut()
            .context("wait for the Git comparison to finish")?;
        if let Some(text) = editor.active_baseline_mut() {
            text.execute(BASELINE_VIEW, command)
        } else {
            let pane = editor.pane;
            documents.execute(pane.buffer_id, pane.view_id, command)
        }
    }

    fn move_selection_head(&mut self, documents: &mut Documents, head: SelectionPoint) {
        let selection = self
            .text_selection
            .as_mut()
            .expect("moving the Project Diff selection requires an anchor");
        selection.head = head;
        let source = head.source;
        let follows_current = selection.split_side == Some(SectionSource::Current);
        self.active = head.file;
        self.enter_row = None;
        let editor = self
            .editor_mut(head.file)
            .expect("the selection head refers to a loaded comparison");
        editor.goto_section_point(documents, source, head.offset);
        if follows_current {
            editor.follow_split_deletion();
        }
        self.sync_selection_head(documents);
    }

    fn sync_selection_head(&mut self, documents: &Documents) {
        if let Some((source, offset)) = self.active_source(documents) {
            self.text_selection.as_mut().unwrap().head = SelectionPoint {
                file: self.active,
                source,
                offset,
            };
        }
        self.update_selection_sources(documents);
    }

    fn selection_source<'a>(
        &'a self,
        file: usize,
        source: SectionSource,
        documents: &'a Documents,
    ) -> Result<(&'a DiffEditor, &'a zess_text::TextBuffer)> {
        let target = &self.files[file];
        let changes = self.changes.borrow();
        let cache = changes
            .sections
            .get(
                &self
                    .visible_key(file)
                    .context("the selected file is no longer in the Project Diff")?,
            )
            .filter(|cache| cache.revision == self.revision(&target.path))
            .with_context(|| {
                format!(
                    "wait for the selected Git comparison for {} to finish",
                    target.path
                )
            })?;
        let editor = self.editor(file).ok_or_else(|| {
            let error = cache
                .content
                .as_ref()
                .expect_err("a cached section has an editor or a comparison error");
            let error = match error {
                GitComparisonUnavailable::Binary => anyhow::anyhow!("Binary file"),
                GitComparisonUnavailable::Failed { error } => anyhow::Error::new(error.clone()),
            };
            error.context(format!("cannot select {}", target.path))
        })?;
        let text = editor
            .section_source(documents, source)
            .with_context(|| format!("selected source for {} is unavailable", target.path))?;
        Ok((editor, text))
    }

    fn ensure_selection_head_ready(&self, selection: &ProjectSelection) -> Result<()> {
        ensure!(
            !self.awaiting_combined_section(selection.head.file),
            "wait for the selected Git comparison to finish"
        );
        Ok(())
    }

    fn restore_source_selection(&mut self, documents: &mut Documents) {
        let Some(selection) = &self.text_selection else {
            return;
        };
        let anchor = selection.anchor;
        let head = selection.head;
        let layout = selection.layout();
        let mode = selection.mode.clone();
        if anchor.file != head.file || anchor.source != head.source {
            return;
        }
        let editor = self
            .active_editor_mut()
            .expect("the selection head belongs to a loaded comparison");
        if editor.selection_crosses_gap(
            documents,
            layout,
            anchor.source,
            anchor.offset,
            head.offset,
        ) {
            return;
        }
        editor.set_section_selection(documents, anchor.source, anchor.offset, head.offset, mode);
        self.text_selection = None;
    }

    fn clear_text_selection(&mut self, documents: &mut Documents) -> Result<()> {
        if self.text_selection.take().is_some() {
            self.drag = None;
            if let Some((source, offset)) = self.active_source(documents) {
                self.active_editor_mut()
                    .unwrap()
                    .goto_section_point(documents, source, offset);
                self.execute_at_head(documents, TextCommand::Escape)?;
            }
        }
        Ok(())
    }

    fn section_selection(&self, file: usize, documents: &Documents) -> Option<SectionSelection> {
        let selection = self.text_selection.as_ref()?;
        let (start, end) = self
            .ordered_points(
                documents,
                selection.anchor,
                selection.head,
                selection.split_side,
            )
            .ok()?;
        if !(start.file..=end.file).contains(&file) || self.awaiting_combined_section(file) {
            return None;
        }
        let editor = self
            .editor(file)
            .filter(|editor| editor.section_layout_ready(documents))?;
        let baseline = editor.section_source(documents, SectionSource::Baseline)?;
        if selection.split_side == Some(SectionSource::Baseline) {
            let source = start.source;
            let text = editor.section_source(documents, source)?;
            let start = if file == start.file { start.offset } else { 0 };
            let end = if file == end.file {
                text.grapheme_end(end.offset)
            } else {
                text.rope().len_chars()
            };
            return Some(SectionSelection::Source {
                source,
                range: start..end,
            });
        }
        let current = documents.text(editor.pane.buffer_id)?;
        let boundary = |point: SelectionPoint, inclusive| {
            editor.unified_boundary(
                documents,
                selection.layout(),
                point.source,
                point.offset,
                inclusive,
            )
        };
        let (left, old_left) = if file == start.file {
            boundary(start, false)
        } else {
            (0, 0)
        };
        let (right, old_right) = if file == end.file {
            boundary(end, true)
        } else {
            (current.rope().len_chars(), baseline.rope().len_chars())
        };
        Some(SectionSelection::Unified {
            layout: selection.layout(),
            original: (old_left < old_right).then_some(old_left..old_right),
            current: (left < right).then_some(left..right),
        })
    }

    pub(super) fn combined_head(&self) -> Option<&DiffTarget> {
        self.combined_editor(self.active)?;
        self.files[self.active].staged.as_ref()
    }

    pub(super) fn source_selection(
        &self,
        editor: &DiffEditor,
        documents: &Documents,
    ) -> Result<(SectionSource, Option<std::ops::Range<usize>>)> {
        ensure!(self.active_fresh(), "Wait for the Git comparison to finish");
        ensure!(
            !editor.cursor_on_fold_marker(documents),
            "Expand the fold to select a source line"
        );
        let Some(selection) = &self.text_selection else {
            return Ok((editor.cursor_source_line(documents)?.0, None));
        };
        self.ensure_selection_head_ready(selection)?;
        ensure!(
            selection.anchor.file == self.active && selection.head.file == self.active,
            "Select lines in a single file"
        );
        ensure!(
            selection.sources.get(&self.active).copied()
                == self.source_revision(self.active, documents),
            "The comparison changed. Select the lines again"
        );
        let selection = self
            .section_selection(self.active, documents)
            .context("Wait for the Git comparison to finish")?;
        match selection {
            SectionSelection::Source { source, range } => Ok((source, Some(range))),
            SectionSelection::Unified {
                layout,
                original,
                current,
            } => {
                let mut deletions = original
                    .into_iter()
                    .flat_map(|range| editor.unified_deletions(documents, layout, range));
                match (current, deletions.next()) {
                    (Some(range), None) => Ok((SectionSource::Current, Some(range))),
                    (None, Some((_, range))) if deletions.next().is_none() => {
                        Ok((SectionSource::Baseline, Some(range)))
                    }
                    _ => anyhow::bail!("Select a continuous range on one side of the diff"),
                }
            }
        }
    }

    fn selected_text(&self, documents: &Documents) -> Result<(String, char)> {
        let selection = self
            .text_selection
            .as_ref()
            .expect("yank has a Project Diff selection");
        self.ensure_selection_head_ready(selection)?;
        let (start, end) = selection.bounds();
        let mut content = String::new();
        let mut register = selection.register;
        for file in start.file..=end.file {
            let source = if file == selection.head.file {
                selection.head.source
            } else {
                SectionSource::Baseline
            };
            let (editor, text) = self.selection_source(file, source, documents)?;
            if file == selection.head.file {
                let view = if source == SectionSource::Baseline {
                    BASELINE_VIEW
                } else {
                    editor.pane.view_id
                };
                register = text.view(view).selected_register().or(register);
            }
            let selected = self
                .section_selection(file, documents)
                .context("wait for the selected comparison to finish")?;
            let mut append = |source, range: std::ops::Range<usize>| -> Result<()> {
                if range.is_empty() {
                    return Ok(());
                }
                let text = editor
                    .section_source(documents, source)
                    .context("selected source is unavailable")?;
                for visible in editor.visible_characters(text, source, range) {
                    if !content.is_empty() && !content.ends_with('\n') {
                        content.push('\n');
                    }
                    for chunk in text.rope().slice(visible).chunks() {
                        content.push_str(chunk);
                    }
                }
                Ok(())
            };
            match selected {
                SectionSelection::Source { source, range } => append(source, range)?,
                SectionSelection::Unified {
                    layout,
                    original,
                    current,
                } => {
                    let mut current = current.unwrap_or_default();
                    if let Some(original) = original {
                        for (insertion, deletion) in
                            editor.unified_deletions(documents, layout, original)
                        {
                            if !current.is_empty() {
                                append(SectionSource::Current, current.start..insertion)?;
                                current.start = insertion;
                            }
                            append(SectionSource::Baseline, deletion)?;
                        }
                    }
                    append(SectionSource::Current, current)?;
                }
            }
        }
        Ok((content, register.unwrap_or('"')))
    }

    pub(super) fn retain_comparison_documents(&self, in_use: &mut BTreeSet<u64>) {
        in_use.extend(self.retained.values().map(|editor| editor.pane.buffer_id));
        in_use.extend(
            self.combined
                .values()
                .map(|section| section.editor.pane.buffer_id),
        );
    }

    pub(super) fn discard_comparison_documents(&mut self, owns: &BTreeSet<u64>) {
        if self.text_selection.as_ref().is_some_and(|selection| {
            selection
                .sources
                .values()
                .any(|source| owns.contains(&source.buffer))
        }) || self
            .drag
            .is_some_and(|anchor| owns.contains(&anchor.revision.buffer))
        {
            self.invalidate_selection();
        }
        self.combined
            .retain(|_, combined| !owns.contains(&combined.editor.pane.buffer_id));
        self.retained
            .retain(|_, editor| !owns.contains(&editor.pane.buffer_id));
        self.editors
            .retain(|_, editor| !owns.contains(&editor.pane.buffer_id));
    }

    pub(super) fn active_editor(&self) -> Option<&DiffEditor> {
        self.editor(self.active)
    }

    pub(super) fn active_editor_mut(&mut self) -> Option<&mut DiffEditor> {
        self.editor_mut(self.active)
    }

    pub(super) fn awaiting_replacement(&self) -> bool {
        self.retained(self.active)
            || self.files.get(self.active).is_some_and(|file| {
                file.worktree.is_none() && self.combined.contains_key(&file.path)
            })
    }

    pub(super) fn active_fresh(&self) -> bool {
        self.section_fresh(self.active)
    }

    fn section_fresh(&self, position: usize) -> bool {
        let Some(file) = self.files.get(position) else {
            return false;
        };
        if self.retained(position)
            || self.needed(position).is_some()
            || self.awaiting_combined_section(position)
        {
            return false;
        }
        let unstaged = file.editor(DiffSide::Unstaged, &self.editors);
        if unstaged.is_some_and(|editor| editor.optimistic_index().is_some()) {
            return false;
        }
        let Some(combined) = self.combined.get(&file.path) else {
            return true;
        };
        if self.explicit_side(file).is_some() {
            return true;
        }
        let (Some(staged), Some(unstaged)) =
            (file.editor(DiffSide::Staged, &self.editors), unstaged)
        else {
            return false;
        };
        combined.matches_sources(staged, unstaged)
    }

    pub(super) fn active_unavailable(&self) -> bool {
        self.visible_key(self.active)
            .is_some_and(|key| self.unavailable(&key))
    }

    fn set_top(&mut self, top: SectionPosition) {
        self.direction = match top.cmp(&self.top) {
            std::cmp::Ordering::Less => ScrollDirection::Up,
            std::cmp::Ordering::Greater => ScrollDirection::Down,
            std::cmp::Ordering::Equal => return,
        };
        self.top = top;
        self.top_line = None;
    }

    pub(super) fn active_combined(&self) -> bool {
        self.combined_editor(self.active).is_some()
    }

    pub(super) fn jump_file(
        &self,
        side: DiffSide,
        target: &DiffTarget,
        combined: bool,
        source: SectionSource,
        documents: &Documents,
    ) -> Option<usize> {
        let index = self.file(&target.path)?;
        let file = &self.files[index];
        if self.retained(index) || file.target(side) != Some(target) {
            return None;
        }
        let editor = if combined {
            &self.combined.get(&target.path)?.editor
        } else {
            file.editor(side, &self.editors)?
        };
        editor.section_source(documents, source)?;
        Some(index)
    }

    pub(super) fn jump_viewport(&self, documents: &mut Documents) -> Option<ProjectViewport> {
        Some(ProjectViewport {
            path: self.files.get(self.top.file)?.path.clone(),
            row: self.top.row,
            line: self
                .top_line
                .zip(self.editor(self.top.file))
                .map(|(point, editor)| editor.track_viewport_anchor(documents, point)),
        })
    }

    pub(super) fn restore_jump(
        &mut self,
        file: usize,
        side: DiffSide,
        combined: bool,
        point: &jumps::GitPoint,
        viewport: &ProjectViewport,
        documents: &mut Documents,
    ) {
        self.jump(file);
        let entry = &self.files[file];
        self.explicit_comparison = if combined || !entry.combines_sources() {
            None
        } else {
            Some((entry.path.clone(), side))
        };
        self.enter_row = None;
        let editor = self
            .active_editor_mut()
            .expect("the selected comparison was loaded before the jump");
        point.restore_section(editor, documents);

        if let Some(file) = self.file(&viewport.path) {
            self.set_top(SectionPosition {
                file,
                row: viewport.row,
            });
            self.top_line = viewport
                .line
                .as_ref()
                .and_then(|anchor| anchor.resolve(documents));
        } else {
            self.active_editor_mut()
                .unwrap()
                .set_scroll_mode(documents, ScrollMode::FollowSelection);
        }
    }

    fn jump(&mut self, file: usize) {
        self.begin_entry(file, SectionEntry::Row(0));
        self.set_top(SectionPosition { file, row: 0 });
        self.top_line = None;
    }

    fn begin_entry(&mut self, file: usize, entry: SectionEntry) {
        self.cancel_hunk_jump();
        self.text_selection = None;
        self.active = file;
        self.cursor = ViewportCursor::Last(None);
        self.enter_row = Some(entry);
        self.drag = None;
    }

    fn retain_sections(&mut self, files: &[ProjectFile]) {
        let by_path: HashMap<_, _> = files
            .iter()
            .map(|file| (file.path.as_str(), file))
            .collect();
        self.retained
            .retain(|path, _| by_path.contains_key(path.as_str()));
        self.combined
            .retain(|path, _| by_path.contains_key(path.as_str()));
        let mut reload = Vec::new();
        for (index, previous) in self.files.iter().enumerate() {
            let Some(next) = by_path.get(previous.path.as_str()) else {
                continue;
            };
            if *next == previous {
                continue;
            }
            // Once the explicit side closes, the hidden combined editor must
            // not replace the position of the comparison the user was reading.
            if self.explicit_side(previous).is_some() && !next.combines_sources() {
                self.combined.remove(&previous.path);
            }
            let Some(key) = self.displayed_comparison_key(index) else {
                continue;
            };
            let included = next.target(key.0) == Some(&key.1);
            let combining = next.combines_sources() && !previous.combines_sources();
            if (!included || combining)
                && self
                    .editors
                    .get(&key)
                    .is_some_and(DiffEditor::has_comparison)
                && let Some(editor) = self.editors.remove(&key)
            {
                self.retained.insert(previous.path.clone(), editor);
                if included {
                    reload.push(key);
                }
            }
        }
        if !reload.is_empty() {
            let changes = Rc::clone(&self.changes);
            let data = changes.borrow();
            for key in reload {
                if let Some(section) = data.sections.get(&key) {
                    self.update_editor(&key, section);
                }
            }
        }
        self.editors.retain(|(side, target), _| {
            by_path
                .get(target.path.as_str())
                .is_some_and(|file| file.target(*side) == Some(target))
        });
    }

    fn update_files(
        &mut self,
        files: Rc<[ProjectFile]>,
        primary: Option<&str>,
        documents: &Documents,
    ) {
        if Rc::ptr_eq(&self.files, &files) {
            if let Some(file) = primary.and_then(|id| self.find(id))
                && file != self.active
            {
                self.jump(file);
            }
            return;
        }

        // Applying the patch can reorder the sidebar while the destination is loading.
        let hunk_jump = self.hunk_jump.take().and_then(|mut jump| {
            let relocate = |index: usize| {
                let path = &self.files[index].path;
                files.iter().position(|file| file.path == *path)
            };
            jump.file = relocate(jump.file)?;
            if let Some((file, _)) = &mut jump.destination {
                *file = relocate(*file)?;
            }
            Some(jump)
        });
        let selected = self.selected_files();
        if self.files.get(selected.clone()) != files.get(selected) {
            self.invalidate_selection();
        }
        let previous_active = self.files.get(self.active).map(|file| file.path.clone());
        let previous_top = self.files.get(self.top.file).map(|file| file.path.clone());
        let offset = self.cursor_offset(documents);
        self.retain_sections(&files);
        self.files = files;
        let active = primary
            .and_then(|id| self.find(id))
            .or_else(|| self.file(previous_active.as_deref()?))
            .unwrap_or_else(|| self.active.min(self.files.len().saturating_sub(1)));
        if self.explicit_comparison.as_ref().is_some_and(|(path, _)| {
            self.file(path)
                .is_none_or(|index| !self.files[index].combines_sources())
        }) {
            self.explicit_comparison = None;
        }
        if self.files.get(active).map(|file| &file.path) == previous_active.as_ref() {
            if let ViewportCursor::Last(Some(cursor)) | ViewportCursor::Restore { cursor, .. } =
                &mut self.cursor
            {
                cursor.file = active;
            }
            self.active = active;
            if let Some(top) = previous_top.as_deref().and_then(|path| self.file(path)) {
                self.top.file = top;
            } else {
                self.set_top(SectionPosition {
                    file: active,
                    row: 0,
                });
                self.top_line = None;
                self.cursor = ViewportCursor::Last(None);
            }
            if let Some(offset) = offset {
                self.restore_cursor_offset(offset, documents);
            }
        } else {
            self.jump(active);
        }
        self.hunk_jump = hunk_jump;
    }

    pub(super) fn has_clean_retained_worktree(&self, documents: &Documents) -> bool {
        self.files.iter().any(|file| {
            file.unsaved_worktree
                .is_some_and(|buffer| documents.modified(buffer) != Some(true))
        })
    }

    pub(super) fn invalidate_comparisons(&mut self, paths: Option<&[String]>) {
        if paths.is_none_or(|paths| {
            self.files
                .get(self.selected_files())
                .is_some_and(|files| files.iter().any(|file| paths.contains(&file.path)))
        }) {
            self.invalidate_selection();
        }
    }

    fn effective_layout(&self) -> Layout {
        self.layout
            .at_width(self.area.map_or(usize::MAX, |area| area.width))
    }

    fn sections(&self, documents: &Documents) -> SectionLayout<impl Fn(usize) -> usize> {
        let layout = self.effective_layout();
        SectionLayout::new(self.files.len(), move |file| {
            self.editor(file)
                .map_or(1, |editor| editor.section_len(documents, layout))
        })
    }

    // A cached layout remains usable during a refresh. An unavailable comparison
    // has a known height of one header and one message row.
    fn loaded_rows(&self, file: usize, documents: &Documents) -> Option<usize> {
        let Some(editor) = self.editor(file) else {
            return self
                .changes
                .borrow()
                .sections
                .contains_key(&self.visible_key(file)?)
                .then_some(2);
        };
        if !editor.has_comparison() {
            return None;
        }
        if let Some(path) = self.combined_path(file)
            && !self.combined.contains_key(path)
        {
            let staged = self.files[file].staged.as_ref()?;
            let key = (DiffSide::Staged, staged.clone());
            self.changes.borrow().sections.get(&key)?;
            if let Some(staged) = self.editors.get(&key)
                && !staged.section_layout_ready(documents)
            {
                return None;
            }
        }
        Some(1 + editor.section_len(documents, self.effective_layout()))
    }

    fn scroll(
        &mut self,
        origin: ScrollOrigin,
        direction: Direction,
        distance: usize,
        mut area: PreviewArea,
        documents: &mut Documents,
    ) {
        if self.files.is_empty() {
            return;
        }
        area.height = area.height.saturating_sub(1);
        match direction {
            Direction::Left | Direction::Right => {
                let step = isize::try_from(distance).unwrap_or(isize::MAX);
                let delta = if direction == Direction::Left {
                    -step
                } else {
                    step
                };
                let layout = self.effective_layout();
                let visible = self.sections(documents).visible(self.top, area);
                let mut moved = false;
                for section in visible {
                    if section.body.height > 0
                        && let Some(editor) = self.editor_mut(section.file)
                    {
                        moved |= editor.scroll_section_columns(documents, layout, delta);
                    }
                }
                if !moved {
                    return;
                }
            }
            Direction::Up => self.scroll_rows(
                origin,
                ScrollDirection::Up,
                distance,
                area.height,
                documents,
            ),
            Direction::Down => self.scroll_rows(
                origin,
                ScrollDirection::Down,
                distance,
                area.height,
                documents,
            ),
        }
        self.cancel_hunk_jump();
    }

    fn scroll_rows(
        &mut self,
        origin: ScrollOrigin,
        direction: ScrollDirection,
        distance: usize,
        height: usize,
        documents: &mut Documents,
    ) {
        self.direction = direction;
        let delta = match direction {
            ScrollDirection::Up => {
                let mut available = self.top.row;
                for file in (0..self.top.file).rev() {
                    if available >= distance {
                        break;
                    }
                    let Some(rows) = self.loaded_rows(file, documents) else {
                        break;
                    };
                    available += rows;
                }
                -isize::try_from(distance.min(available)).unwrap_or(isize::MAX)
            }
            ScrollDirection::Down => {
                // Only the header and loading row may enter at the bottom.
                let keep = height.saturating_sub(2);
                let mut available = 0usize;
                let mut row = self.top.row;
                let mut step = distance;
                for file in self.top.file..self.files.len() {
                    let Some(rows) = self.loaded_rows(file, documents) else {
                        step = available.saturating_sub(keep);
                        break;
                    };
                    available += rows.saturating_sub(row);
                    if available >= distance.saturating_add(keep) {
                        break;
                    }
                    row = 0;
                }
                isize::try_from(step).unwrap_or(isize::MAX)
            }
        };
        let next = self.sections(documents).shifted(self.top, delta);
        if matches!(origin, ScrollOrigin::Mouse)
            && !self.has_text_selection()
            && (next.file != self.top.file || self.active != next.file)
        {
            self.active = next.file;
            let row = next.row.saturating_sub(1);
            self.enter_row = Some(match self.effective_layout() {
                Layout::Unified => SectionEntry::Vertical { row, column: 0 },
                Layout::Split => SectionEntry::Row(row),
            });
        }
        if let Some(editor) = self.active_editor_mut() {
            editor.set_scroll_mode(documents, ScrollMode::UserControlled);
        }
        self.set_top(next);
    }

    pub(super) fn change_layout(&mut self, layout: Option<Layout>) {
        if self.layout.set_or_toggle(layout) {
            self.cursor = ViewportCursor::Last(None);
        }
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
                .map(|editor| editor.section_unfolded_row(layout, row))
        });
        if matches!(command, OpenAll | CloseAll) {
            let open = matches!(command, OpenAll);
            self.folds_open = open;
            for editor in self.editors.values_mut().chain(self.retained.values_mut()) {
                editor.set_section_folds_open(open);
            }
            for combined in self.combined.values_mut() {
                combined.editor.set_section_folds_open(open);
            }
            if let Some(editor) = self.active_editor_mut() {
                editor.take_hunk_count(documents);
                if !open {
                    editor.keep_section_cursor_on_fold(documents);
                }
            }
        } else if let Some(editor) = self.active_editor_mut() {
            editor.section_fold_command(documents, layout, command);
        }
        if let Some(top) = top
            && let Some(editor) = self.editor(self.top.file)
        {
            self.top.row = 1 + editor.section_display_row(layout, top);
            self.top_line = None;
        }
        self.cursor = ViewportCursor::Last(None);
    }

    fn cursor_offset(&self, documents: &Documents) -> Option<isize> {
        if let ViewportCursor::Restore { cursor, offset } = self.cursor
            && self.source_cursor(documents) == Some(cursor)
        {
            return Some(offset);
        }
        // A provisional Index comparison has different rows from the incoming HEAD comparison.
        if self.enter_row.is_some()
            || self.awaiting_combined_section(self.active) && !self.retained(self.active)
            || self.cursor.last()? != self.source_cursor(documents)?
        {
            return None;
        }
        self.viewport_offset(self.cursor_position(documents)?, documents)
    }

    fn viewport_offset(&self, cursor: SectionPosition, documents: &Documents) -> Option<isize> {
        let height = self.area?.height.saturating_sub(1);
        self.sections(documents).offset(self.top, cursor, height)
    }

    fn restore_cursor_offset(&mut self, offset: isize, documents: &Documents) {
        if let Some(cursor) = self.cursor_position(documents) {
            let top = self.sections(documents).shifted(cursor, -offset);
            self.top = top;
            self.top_line = None;
            self.cursor = ViewportCursor::Last(self.source_cursor(documents));
        }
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

    fn source_cursor(&self, documents: &Documents) -> Option<SectionCursor> {
        let editor = self.active_editor()?;
        let line = editor.cursor_source_line(documents).ok()?;
        Some(SectionCursor {
            continuation: editor.cursor_continuation(documents, self.effective_layout()),
            file: self.active,
            line,
        })
    }

    fn take_vertical_motion(&mut self, documents: &mut Documents) -> Option<(usize, u32)> {
        let layout = self.effective_layout();
        let Some(editor) = self.active_editor_mut() else {
            return Some((1, 0));
        };
        let projected = layout == Layout::Unified || editor.follows_current();
        let take = |text: &mut zess_text::TextBuffer, view_id| {
            let view = text.view(view_id);
            let multiple_cursors = projected && view.selection_count() != 1;
            if view.mode() != "normal" || multiple_cursors {
                return None;
            }
            let count = view.command_count().value().unwrap_or(1);
            let column = if projected {
                text.vertical_column(view_id)
            } else {
                0
            };
            text.cancel_pending_command(view_id);
            Some((count, column))
        };
        if let Some(text) = editor.active_baseline_mut() {
            take(text, BASELINE_VIEW)
        } else {
            let pane = editor.pane;
            documents
                .edit_existing_view(pane.buffer_id, pane.view_id, |text| {
                    take(text, pane.view_id)
                })
                .unwrap_or(Some((1, 0)))
        }
    }

    pub(super) fn half_page(&mut self, down: bool, documents: &mut Documents) -> bool {
        if self.files.is_empty() {
            return false;
        }
        let Some((count, column)) = self.take_vertical_motion(documents) else {
            return false;
        };
        let baseline = self
            .active_editor()
            .is_some_and(|editor| !editor.follows_current());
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
        let target = self.sections(documents).shifted(cursor, delta);
        let mut top = self.sections(documents).shifted(self.top, delta);
        let mut row = target.row.saturating_sub(1);
        if self.effective_layout() == Layout::Split
            && let Some(editor) = self.editor(target.file)
        {
            let destination =
                editor.page_row(documents, row, target.file == self.active && baseline, down);
            top = self
                .sections(documents)
                .shifted(top, destination.cast_signed() - row.cast_signed());
            row = destination;
        }
        self.set_top(top);
        self.enter_row = if self.effective_layout() == Layout::Unified {
            Some(SectionEntry::Vertical { row, column })
        } else if target.file == self.active && baseline {
            Some(SectionEntry::Baseline(row))
        } else {
            Some(SectionEntry::Row(row))
        };
        self.active = target.file;
        self.cursor = ViewportCursor::Last(None);
        true
    }

    fn enter(&mut self, documents: &mut Documents) -> Option<CursorNavigation> {
        let layout = self.effective_layout();
        if self.retained(self.active)
            || self.awaiting_combined_section(self.active)
                && matches!(
                    self.enter_row,
                    Some(SectionEntry::FirstChange(_) | SectionEntry::Symbol(..))
                )
        {
            return None;
        }
        if matches!(self.enter_row, Some(SectionEntry::FirstChange(_))) {
            let Some(editor) = self
                .active_editor_mut()
                .filter(|editor| editor.section_layout_ready(documents))
            else {
                return None;
            };
            let first = editor.project_hunks().next().cloned();
            if let Some(change) = first {
                let source = hunk_source(&change, false);
                let line = source.comparison_ranges(&change).0.start;
                editor
                    .goto_hunk_line(documents, source == SectionSource::Baseline, line)
                    .expect("the first change belongs to a loaded section");
                if layout == Layout::Split {
                    editor.follow_split_deletion();
                }
                let Some(SectionEntry::FirstChange(navigation)) = self.enter_row.take() else {
                    unreachable!("the first change was selected above");
                };
                self.cursor = ViewportCursor::RevealHunk;
                return Some(navigation);
            }
            self.enter_row = Some(SectionEntry::Row(0));
        }
        let source_line = match self.enter_row {
            Some(SectionEntry::SourceLine(source, line)) => Some((source, line)),
            Some(SectionEntry::Symbol(line, _)) => Some((SectionSource::Current, line)),
            _ => None,
        };
        if let Some((source, line)) = source_line {
            // A retained section still displays the previous document while the
            // remaining side loads. Apply the source line to its replacement.
            if let Some(file) = self.files.get(self.active)
                && !file.combines_sources()
                && self.combined.contains_key(&file.path)
            {
                return None;
            }
            let Some(editor) = self
                .active_editor_mut()
                .filter(|editor| editor.section_layout_ready(documents))
            else {
                return None;
            };
            editor.goto_section_source_line(documents, layout, source, line);
            if let Some(SectionEntry::Symbol(_, navigation)) = self.enter_row.take() {
                self.cursor = ViewportCursor::Last(None);
                return Some(navigation);
            }
            self.cursor = ViewportCursor::Last(self.source_cursor(documents));
            return Some(CursorNavigation::Move);
        }
        let (row, baseline, column) = match self.enter_row {
            Some(SectionEntry::Row(row)) => (row, false, None),
            Some(SectionEntry::Baseline(row)) => (row, true, None),
            Some(SectionEntry::Vertical { row, column }) => (row, false, Some(column)),
            Some(
                SectionEntry::SourceLine(..)
                | SectionEntry::Symbol(..)
                | SectionEntry::FirstChange(_),
            ) => {
                unreachable!("a source line enters above")
            }
            None => return None,
        };
        if let Some(editor) = self.active_editor_mut()
            && editor.section_layout_ready(documents)
        {
            if let Some(column) = column {
                let (source, line) = editor.section_line(documents, layout, row);
                editor.goto_vertical_point(documents, source, line, column);
                if layout == Layout::Split {
                    editor.follow_split_deletion();
                }
            } else {
                editor.goto_section_row(documents, layout, row, baseline);
            }
            editor.enter_fragment(documents, layout, row);
            self.enter_row = None;
            self.cursor = ViewportCursor::Last(
                (self.active == self.top.file)
                    .then(|| self.source_cursor(documents))
                    .flatten(),
            );
            return Some(CursorNavigation::Move);
        }
        None
    }

    fn fresh(&self, key: &ComparisonKey) -> bool {
        self.changes
            .borrow()
            .sections
            .get(key)
            .is_some_and(|cached| cached.revision == self.revision(&key.1.path))
    }

    fn needed(&self, file: usize) -> Option<ComparisonKey> {
        let key = self.key(file)?;
        if !self.fresh(&key) {
            return Some(key);
        }
        self.editors.get(&key)?;
        let staged = (DiffSide::Staged, self.files[file].staged.clone()?);
        (self.combined_path(file).is_some() && !self.fresh(&staged)).then_some(staged)
    }

    fn cancel_hunk_jump(&mut self) {
        self.navigation = None;
        self.hunk_jump = None;
        if matches!(self.cursor, ViewportCursor::RevealHunk) {
            self.cursor = ViewportCursor::Last(None);
        }
    }

    fn begin_hunk_jump(
        &mut self,
        motion: HunkMotion,
        sidebar_count: Option<usize>,
        navigation: CursorNavigation,
        documents: &mut Documents,
    ) {
        if self.files.is_empty() {
            return;
        }
        let count = sidebar_count.unwrap_or_else(|| {
            self.active_editor_mut()
                .map_or(1, |editor| editor.take_hunk_count(documents))
        });
        let file = match motion {
            HunkMotion::First => 0,
            HunkMotion::Last => self.files.len() - 1,
            _ => self.active,
        };
        let baseline = sidebar_count.is_none()
            && self
                .active_editor()
                .is_some_and(|editor| !editor.follows_current());
        let cursor = if motion.is_edge() {
            None
        } else {
            self.source_cursor(documents).map(|cursor| cursor.line)
        };
        self.hunk_jump = Some(HunkJump {
            kind: HunkJumpKind::Motion {
                sidebar: sidebar_count.is_some(),
                navigation,
            },
            motion,
            file,
            baseline,
            cursor,
            remaining: if motion.is_edge() { 1 } else { count },
            destination: None,
        });
    }

    fn patch_target(
        &self,
        documents: &Documents,
        file: usize,
        hunks: &ProjectHunks,
    ) -> Option<StageTarget> {
        let editor = self.editor(file)?;
        let cursor = if let Some(selection) = &self.text_selection {
            let (_, edge) = self
                .ordered_points(
                    documents,
                    selection.anchor,
                    selection.head,
                    selection.split_side,
                )
                .ok()?;
            editor
                .section_source(documents, edge.source)
                .map(|text| (edge.source, text.rope().char_to_line(edge.offset)))
        } else {
            editor.patch_selection_end(documents)
        }?;
        let layout = self.effective_layout();
        editor.stage_target(layout, cursor, hunks)
    }

    fn prepare_patch_jump(
        &mut self,
        documents: &Documents,
        pending: Vec<PatchSource>,
        target: Option<StageTarget>,
    ) {
        let file = *self.patch_files().end();
        let destination = target.map(|target| (file, HunkDestination::Stage(target)));
        let start = if destination.is_some() {
            file
        } else {
            file + 1
        };
        if start == self.files.len() {
            self.hunk_jump = None;
            return;
        }
        let mut jump = HunkJump {
            kind: HunkJumpKind::Stage { pending },
            motion: HunkMotion::Next,
            file: start,
            baseline: false,
            cursor: None,
            remaining: usize::from(destination.is_none()),
            destination,
        };
        // Capture the next visible change before an optimistic index update can reshape the diff.
        self.find_hunk(&mut jump, documents);
        self.hunk_jump = (jump.remaining > 0 || jump.destination.is_some()).then_some(jump);
    }

    fn hunk_pending(&self, file: usize, documents: &Documents) -> bool {
        self.needed(file).is_some()
            || self.computing_combined_section(file)
            || self.retained(file)
            || self
                .editor(file)
                .is_some_and(|editor| !editor.section_layout_ready(documents))
            || self.combined_path(file).is_some()
                && self.files[file]
                    .editor(DiffSide::Staged, &self.editors)
                    .is_some_and(|editor| !editor.section_layout_ready(documents))
    }

    fn jump_section(&self, jump: &HunkJump, documents: &Documents) -> HunkSection<'_> {
        if matches!(jump.kind, HunkJumpKind::Stage { .. }) {
            return self.patch_section(jump.file, documents);
        }
        if self.hunk_pending(jump.file, documents) {
            return HunkSection::Pending;
        }
        self.editor(jump.file)
            .map_or(HunkSection::Unavailable, HunkSection::Ready)
    }

    fn find_hunk(&self, jump: &mut HunkJump, documents: &Documents) {
        while jump.remaining > 0 {
            let stage = matches!(jump.kind, HunkJumpKind::Stage { .. });
            let file = &self.files[jump.file];
            let section = if stage
                && !file.has_unstaged_changes
                && !self.retained(jump.file)
                && !file
                    .editor(DiffSide::Unstaged, &self.editors)
                    .is_some_and(|editor| documents.modified(editor.pane.buffer_id) == Some(true))
            {
                HunkSection::Unavailable
            } else {
                self.jump_section(jump, documents)
            };
            if matches!(section, HunkSection::Pending) {
                return;
            }
            if let HunkSection::Ready(editor) = section {
                let mut hunks = editor
                    .project_hunks()
                    .enumerate()
                    .filter_map(|(index, change)| {
                        if stage {
                            return editor.first_stage_target(index).map(HunkDestination::Stage);
                        }
                        let matches = jump.cursor.is_none_or(|(source, line)| {
                            let (rows, _) = source.comparison_ranges(change);
                            if jump.motion.forward() {
                                rows.start > line
                            } else {
                                rows.end <= line
                            }
                        });
                        matches.then(|| HunkDestination::Motion(change.clone()))
                    });
                while jump.remaining > 0 {
                    let hunk = if jump.motion.forward() {
                        hunks.next()
                    } else {
                        hunks.next_back()
                    };
                    let Some(hunk) = hunk else {
                        break;
                    };
                    jump.destination = Some((jump.file, hunk));
                    jump.remaining -= 1;
                }
            }
            if jump.remaining == 0 {
                break;
            }
            let next = if jump.motion.forward() {
                (jump.file + 1 < self.files.len()).then_some(jump.file + 1)
            } else {
                jump.file.checked_sub(1)
            };
            let Some(file) = next else {
                jump.remaining = 0;
                break;
            };
            jump.file = file;
            jump.cursor = None;
        }
        if let Some((file, _)) = &jump.destination {
            jump.file = *file;
        }
    }

    fn advance_hunk_jump(
        &mut self,
        documents: &mut Documents,
        sidebar: bool,
    ) -> Option<HunkJumpKind> {
        let mut jump = self.hunk_jump.take()?;
        if sidebar != matches!(jump.kind, HunkJumpKind::Motion { sidebar: true, .. }) {
            return None;
        }
        if jump.kind.awaiting_patch() {
            self.hunk_jump = Some(jump);
            return None;
        }
        self.find_hunk(&mut jump, documents);
        if jump.remaining == 0 && jump.destination.is_none() {
            return None;
        }
        let editor = match self.jump_section(&jump, documents) {
            HunkSection::Pending => {
                self.hunk_jump = Some(jump);
                return None;
            }
            HunkSection::Unavailable | HunkSection::Filtered => return None,
            HunkSection::Ready(editor) => editor,
        };
        let (file, hunk) = jump.destination?;
        let split = self.effective_layout() == Layout::Split;
        let (source, line) = match &hunk {
            HunkDestination::Stage(target) => editor.resolve_stage_target(*target)?,
            HunkDestination::Motion(hunk) => {
                let source = hunk_source(hunk, jump.baseline);
                let (target, _) = source.comparison_ranges(hunk);
                if !editor
                    .project_hunks()
                    .any(|change| source.comparison_ranges(change).0 == target)
                {
                    return None;
                }
                (source, target.start)
            }
        };
        let editor = self.editor_mut(file)?;
        let baseline = source == SectionSource::Baseline;
        let within_hunk = if let HunkDestination::Stage(target) = hunk {
            editor.goto_patch_hunk(documents, baseline, line, target);
            target.within_hunk
        } else {
            editor
                .goto_hunk_line(documents, baseline, line)
                .expect("the hunk came from a loaded document");
            false
        };
        if split && baseline && !jump.baseline {
            editor.follow_split_deletion();
        }
        if file != self.active {
            self.active = file;
            self.text_selection = None;
            self.drag = None;
        }
        self.enter_row = None;
        self.cursor = if within_hunk {
            ViewportCursor::Last(None)
        } else {
            ViewportCursor::RevealHunk
        };
        Some(jump.kind)
    }

    fn viewport_read(&self, documents: &Documents) -> Option<ComparisonKey> {
        if let Some(target) = self.next_read(self.active) {
            return Some(target);
        }
        let height = self.area?.height.saturating_sub(1);
        if height == 0 {
            return None;
        }
        let margin = height.div_ceil(2);
        let mut row = self.top.row;
        let mut distance = 0;
        let mut below = None;
        for file in self.top.file..self.files.len() {
            if distance >= height && matches!(self.direction, ScrollDirection::Up) {
                if distance - height <= margin {
                    below = self.next_read(file);
                }
                break;
            }
            if let Some(target) = self.next_read(file) {
                return Some(target);
            }
            if let Some(rows) = self.loaded_rows(file, documents) {
                distance += rows.saturating_sub(row);
            } else if self.editor(file).is_none() && distance < height {
                // Visible placeholders can load concurrently, but their height
                // cannot predict which offscreen files to prefetch.
                distance += self.sections(documents).rows(file).saturating_sub(row);
                if distance >= height {
                    break;
                }
            } else {
                return None;
            }
            if distance >= 2 * height {
                break;
            }
            row = 0;
        }

        match self.direction {
            ScrollDirection::Up => {
                let mut distance = self.top.row;
                for file in (0..self.top.file).rev() {
                    if distance >= height {
                        break;
                    }
                    if let Some(target) = self.next_read(file) {
                        return Some(target);
                    }
                    distance += self.loaded_rows(file, documents)?;
                }
                below
            }
            ScrollDirection::Down if self.top.row <= margin => {
                self.next_read(self.top.file.checked_sub(1)?)
            }
            ScrollDirection::Down => None,
        }
    }

    pub(super) fn update_baseline(
        &mut self,
        buffer: u64,
        baseline: &IndexSnapshot,
        lines: Option<&ComparisonLines>,
    ) {
        for editor in self.editors.values_mut() {
            if editor.pane.buffer_id == buffer {
                editor.set_baseline(baseline.clone());
                if let Some(lines) = lines {
                    editor.share_comparison_lines(lines.clone());
                }
            }
        }
    }

    pub(super) fn stage_head(
        &self,
        buffer: u64,
        documents: &Documents,
        baseline: &str,
    ) -> Option<String> {
        let ((_, target), _) = self.editors.iter().find(|((side, _), editor)| {
            *side == DiffSide::Unstaged && editor.pane.buffer_id == buffer
        })?;
        let file = &self.files[self.file(&target.path)?];
        let key = (DiffSide::Staged, file.staged.clone()?);
        if !self.fresh(&key) {
            return None;
        }
        let editor = self.editors.get(&key)?;
        (documents.text(editor.pane.buffer_id)?.rope() == baseline).then(|| editor.baseline_text())
    }

    pub(super) fn confirm_stage(&mut self, buffer: u64, documents: &Documents) {
        for ((side, target), editor) in &mut self.editors {
            if *side != DiffSide::Unstaged || editor.pane.buffer_id != buffer {
                continue;
            }
            if let Some(combined) = self.combined.get_mut(&target.path) {
                combined.confirm_stage();
            } else if let Some(combined) = CombinedSection::retain_worktree(editor, documents) {
                // If the receipt beats the prediction, keep the worktree layout
                // until the staged comparison loads.
                self.combined.insert(target.path.clone(), combined);
            }
        }
    }

    fn publish_sections(&mut self, documents: &mut Documents) -> bool {
        if self.retained.is_empty() {
            return false;
        }
        let mut changed = false;
        for (file, entry) in self.files.iter().enumerate() {
            if !self.retained.contains_key(&entry.path)
                || self.needed(file).is_some()
                || self.computing_combined_section(file)
            {
                continue;
            }
            let key = self.key(file).expect("each project file has a comparison");
            let combined = self.explicit_side(entry).is_none();
            if combined
                && entry
                    .editor(DiffSide::Staged, &self.editors)
                    .is_some_and(|editor| !editor.section_layout_ready(documents))
            {
                continue;
            }
            let editor = self
                .combined
                .get_mut(&entry.path)
                .filter(|_| combined)
                .map(|section| &mut section.editor)
                .or_else(|| self.editors.get_mut(&key));
            if editor
                .as_ref()
                .is_some_and(|editor| !editor.section_layout_ready(documents))
            {
                continue;
            }
            let previous = self
                .retained
                .remove(&entry.path)
                .expect("the retained section is being replaced");
            if let Some(editor) = editor {
                editor.restore_section_from(&previous, documents);
            }
            changed = true;
        }
        changed
    }

    pub(super) fn poll(&mut self, documents: &mut Documents, awaiting_worktree: bool) -> bool {
        let offset = self.cursor_offset(documents);
        let changed =
            self.poll_sections(documents, awaiting_worktree) | self.publish_sections(documents);
        if changed
            && let Some(offset) = offset
            && let Some(cursor) = self.source_cursor(documents)
        {
            self.cursor = ViewportCursor::Restore { cursor, offset };
        }
        self.restore_sections(documents);
        changed | self.update_selection_sources(documents)
    }

    fn poll_sections(&mut self, documents: &mut Documents, awaiting_worktree: bool) -> bool {
        let mut changed = false;
        let mut has_predictions = false;
        let mut positions = HashMap::new();
        for ((side, target), editor) in &mut self.editors {
            // Applying a prediction replaces the Index and can remove the focused deletion.
            // Preserve its original position before polling the worktree editor.
            if *side == DiffSide::Unstaged
                && editor.optimistic_index().is_none()
                && documents.optimistic_index(editor.pane.buffer_id).is_some()
                && !self.combined.contains_key(&target.path)
            {
                positions.insert(target.path.clone(), editor.section_position(documents));
            }
            changed |= editor.poll_section(documents);
            has_predictions |= editor.optimistic_index().is_some();
        }
        changed
            | self.poll_combined_sections(documents, awaiting_worktree, has_predictions, positions)
    }

    fn poll_combined_sections(
        &mut self,
        documents: &mut Documents,
        awaiting_worktree: bool,
        has_predictions: bool,
        mut positions: HashMap<String, workspace_view::SectionPosition>,
    ) -> bool {
        let mut changed = false;
        for file in self.files.iter() {
            if !has_predictions
                && !file.combines_sources()
                && !self.combined.contains_key(&file.path)
            {
                continue;
            }
            if awaiting_worktree
                && self
                    .combined
                    .get(&file.path)
                    .is_some_and(CombinedSection::stage_confirmed)
            {
                continue;
            }
            let worktree = file.editor(DiffSide::Unstaged, &self.editors);
            let prediction = worktree.and_then(DiffEditor::optimistic_index);
            if file.staged.is_some() && prediction.is_some_and(|index| index.head.is_none()) {
                continue;
            }
            if prediction.is_some_and(|index| index.staged.changes.is_empty()) {
                changed |= self.combined.remove(&file.path).is_some();
                continue;
            }
            let optimistic = prediction.is_some();
            let rollback = self.combined.get(&file.path).is_some_and(|section| {
                section.is_optimistic()
                    && !section.stage_confirmed()
                    && documents
                        .optimistic_index(section.editor.pane.buffer_id)
                        .is_none()
            });
            if !optimistic
                && !rollback
                && [DiffSide::Staged, DiffSide::Unstaged]
                    .into_iter()
                    .any(|side| {
                        file.target(side)
                            .is_some_and(|target| !self.fresh(&(side, target.clone())))
                    })
            {
                continue;
            }
            let published = file.editor(DiffSide::Staged, &self.editors);
            if !optimistic && (published.is_none() || worktree.is_none()) {
                if published
                    .or(worktree)
                    .is_none_or(|editor| editor.section_layout_ready(documents))
                    && let Some(previous) = self.combined.remove(&file.path)
                {
                    if self.explicit_side(file).is_none() {
                        self.retained.insert(file.path.clone(), previous.editor);
                    }
                    changed = true;
                }
                continue;
            }
            let worktree = worktree.expect("a combined comparison requires a worktree editor");
            if !worktree.section_layout_ready(documents)
                || !optimistic
                    && published.is_some_and(|editor| !editor.section_layout_ready(documents))
            {
                continue;
            }
            if let Some(combined) = self.combined.get_mut(&file.path)
                && (combined.matches_prediction(worktree)
                    || published.is_some_and(|editor| combined.matches_sources(editor, worktree)))
            {
                changed |= combined.editor.poll_section_syntax();
                continue;
            }
            let was_combined = self.combined.contains_key(&file.path);
            if let Some(mut combined) = CombinedSection::update(
                || self.combined.remove(&file.path),
                published,
                worktree,
                documents,
                self.folds_open,
            ) {
                if let Some(position) = positions.remove(&file.path) {
                    combined
                        .editor
                        .restore_section_position(position, documents);
                } else if !was_combined && !self.retained.contains_key(&file.path) {
                    combined.editor.restore_section_from(worktree, documents);
                }
                changed = true;
                self.combined.insert(file.path.clone(), combined);
            }
        }
        changed
    }

    fn layout_sections(
        &mut self,
        documents: &Documents,
        area: PreviewArea,
        state: &SessionSnapshot,
    ) {
        let offset = self
            .area
            .filter(|previous| previous.width != area.width)
            .and_then(|_| self.cursor_offset(documents));
        self.area = Some(area);
        let layout = self.effective_layout();
        let active = self.active_editor().map(|editor| editor.pane);
        let combined = self.active_combined() && !self.retained(self.active);
        for (editor, is_combined) in self
            .editors
            .values_mut()
            .chain(self.retained.values_mut())
            .map(|editor| (editor, false))
            .chain(
                self.combined
                    .values_mut()
                    .map(|section| (&mut section.editor, true)),
            )
        {
            editor.sync_section_cursor(
                documents,
                active == Some(editor.pane) && is_combined == combined && self.enter_row.is_none(),
            );
            let options = state
                .views
                .iter()
                .find(|view| {
                    view.buffer_id == editor.pane.buffer_id && view.view_id == editor.pane.view_id
                })
                .or_else(|| {
                    state
                        .views
                        .iter()
                        .find(|view| view.buffer_id == editor.pane.buffer_id)
                })
                .and_then(|view| view.options.as_ref())
                .unwrap_or(&state.text_options);
            editor.layout_section(
                documents,
                area,
                layout,
                zess_plugin::text_wrap_indicator("text", Some(options)),
            );
        }
        if let Some(offset) = offset {
            self.restore_cursor_offset(offset, documents);
        }
    }

    fn reveal_jump(
        &mut self,
        documents: &Documents,
        height: usize,
        cursor: SectionPosition,
        rows: std::ops::Range<usize>,
    ) {
        // The file header precedes the section's display rows.
        let first = 1 + rows.start;
        let offset = zess_ui::jump_cursor_offset(height, rows.len(), cursor.row - first);
        let offset = isize::try_from(offset).expect("the cursor offset fits the terminal height");
        let top = self.sections(documents).shifted(cursor, -offset);
        self.set_top(top);
    }

    fn reveal_cursor_in_viewport(&mut self, documents: &Documents, layout: Layout, height: usize) {
        if let ViewportCursor::Restore { cursor, offset } = self.cursor
            && self
                .source_cursor(documents)
                .is_some_and(|now| now.file == cursor.file && now.line == cursor.line)
        {
            self.restore_cursor_offset(offset, documents);
        }
        if let Some(line) = self.top_line
            && let Some(editor) = self.editor(self.top.file)
        {
            self.top.row = 1 + editor.section_top_row(documents, layout, line);
        }
        let last_row = self
            .sections(documents)
            .rows(self.top.file)
            .saturating_sub(1);
        self.top.row = self.top.row.min(last_row);
        let cursor = self.source_cursor(documents);
        let view = self
            .active_editor()
            .and_then(|editor| editor.active_view(documents));
        if view.is_none_or(|view| view.scroll_mode() == ScrollMode::FollowSelection)
            && self.enter_row.is_none()
            && let Some(position) = self.cursor_position(documents)
        {
            let target = match self.cursor {
                ViewportCursor::RevealHunk => self
                    .active_editor()
                    .and_then(|editor| editor.section_hunk_rows(documents, layout)),
                ViewportCursor::Last(_) | ViewportCursor::Restore { .. } => view
                    .filter(|view| view.jump_pending())
                    .map(|_| position.row - 1..position.row),
            };
            if let Some(rows) = target {
                self.reveal_jump(documents, height, position, rows);
            } else {
                let last = isize::try_from(height.saturating_sub(1)).unwrap_or(isize::MAX);
                let earliest = self.sections(documents).shifted(position, -last);
                self.set_top(self.top.clamp(earliest, position));
            }
        }
        self.cursor = ViewportCursor::Last(cursor);
        if self.top_line.is_none()
            && let Some(row) = self.top.row.checked_sub(1)
            && let Some(editor) = self.editor(self.top.file)
        {
            self.top_line = editor.section_top_line(documents, layout, row);
        }
    }

    fn pending_file_side(&self, file: usize, pages: &Pages) -> Option<DiffSide> {
        let target = &self.files[file];
        pages.pending_git_file_side(&target.path).or_else(|| {
            if !self.retained(file) {
                return None;
            }
            match (&target.staged, target.has_unstaged_changes) {
                (Some(_), false) => Some(DiffSide::Staged),
                (None, true) => Some(DiffSide::Unstaged),
                _ => None,
            }
        })
    }

    fn render(
        &mut self,
        frame: &mut Frame,
        area: PreviewArea,
        documents: &mut Documents,
        focused: bool,
        pages: &Pages,
        (state, config, statuslines): (
            &SessionSnapshot,
            Option<&zess_plugin::StatusConfig>,
            &mut Statuslines,
        ),
    ) {
        self.layout_sections(documents, area, state);
        if self.files.is_empty() {
            return;
        }
        self.update_selection_sources(documents);
        for editor in self.editors.values_mut().chain(self.retained.values_mut()) {
            editor.clear_section_hit();
        }
        for combined in self.combined.values_mut() {
            combined.editor.clear_section_hit();
        }
        let options = config.and_then(|config| config.view_options.get("diff"));
        let loading = loading_text(config, options);
        let filler_char = crate::presentation::diff_filler_char(options);
        let layout = self.effective_layout();
        let height = area.height.saturating_sub(1);
        if height > 0 && area.width > 0 {
            self.reveal_cursor_in_viewport(documents, layout, height);
        }

        let visible = self
            .sections(documents)
            .visible(self.top, PreviewArea { height, ..area });
        for section in visible {
            let file = section.file;
            if let Some(header) = section.header {
                let row = file_header(
                    FileHeader {
                        title: &self.comparison_title(&self.files[file]),
                        style: "status.diff",
                        modified_before_edit: false,
                    },
                    header.width,
                    self.editor(file).and_then(DiffEditor::worktree_pane),
                    documents,
                    state,
                    config,
                );
                add_rows(frame, header, vec![row]);
            }
            let body = section.body;
            if body.height == 0 {
                continue;
            }
            let section_focused = self.active == file && focused;
            let line_numbers = if section_focused
                && let Some(editor) = self.editor(file)
                && let Some(view) = editor.active_view(documents)
            {
                let (_, _, options) = text_view_options(state, editor.pane, config);
                let mode = self.selection_mode().unwrap_or_else(|| view.mode());
                crate::presentation::LineNumbers::new(Some(options), mode, focused, view.cursor().0)
            } else {
                crate::presentation::LineNumbers::Absolute
            };
            let viewport = SectionViewport {
                body,
                filler_char,
                line_numbers,
                first_display_row: section.first_display_row,
                layout,
                file_side: self.pending_file_side(file, pages),
            };
            let Some(key) = self.visible_key(file) else {
                return;
            };
            let revision = self.revision(&key.1.path);
            let selected = self.section_selection(file, documents);
            if !self.retained(file)
                && let Some(path) = self.combined_path(file).map(str::to_owned)
                && let Some(combined) = self.combined.get_mut(&path)
                && documents.contains(combined.editor.pane.buffer_id)
            {
                combined.render(
                    frame,
                    documents,
                    viewport,
                    section_focused,
                    selected.as_ref(),
                );
                continue;
            }
            let changes = self.changes.borrow();
            let editor = self
                .retained
                .get_mut(&key.1.path)
                .or_else(|| self.editors.get_mut(&key));
            match (editor, changes.sections.get(&key)) {
                (Some(editor), _) if documents.contains(editor.pane.buffer_id) => {
                    editor.render_section(
                        frame,
                        documents,
                        viewport,
                        section_focused,
                        selected.as_ref(),
                    );
                }
                (_, Some(cache)) if section.first_display_row == 0 && body.width > 0 => {
                    if let Some(message) =
                        cache.message(revision, documents, statuslines, loading, body.width)
                    {
                        add_rows(frame, body, vec![message]);
                    }
                }
                _ => {}
            }
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "The mouse handler uses the rendered row mapping and checks the dragged source revision before extending a selection across files."
    )]
    fn mouse(
        &mut self,
        event: &MouseEvent,
        scroll_lines: usize,
        documents: &mut Documents,
    ) -> Result<bool> {
        let area = self
            .area
            .filter(|area| area.contains(event.column.into(), event.row.into()));
        let position = match event.kind {
            MouseKind::Press | MouseKind::DoubleClick | MouseKind::Drag => area.and_then(|area| {
                self.sections(documents).at_screen_row(
                    self.top,
                    PreviewArea {
                        height: area.height.saturating_sub(1),
                        ..area
                    },
                    event.row,
                )
            }),
            _ => None,
        };
        if position
            .and_then(|position| self.editor(position.file))
            .is_some_and(|editor| editor.awaiting_geometry(documents))
        {
            return Ok(true);
        }
        if matches!(event.kind, MouseKind::Drag | MouseKind::Release)
            && let Some(anchor) = self.drag
        {
            if event.kind == MouseKind::Release {
                self.drag = None;
                if let Some(editor) = self.editor_mut(anchor.point.file) {
                    editor.mouse(event, scroll_lines, documents)?;
                }
                return Ok(true);
            }
            if let Some(position) = position {
                let file = position.file;
                let hit = self
                    .editor(file)
                    .and_then(|editor| editor.section_hit(event, anchor.split_side));
                let local = file == anchor.point.file
                    && !self.has_text_selection()
                    && (anchor.split_side == Some(SectionSource::Baseline)
                        || hit.is_some_and(|(source, offset)| {
                            let editor = self.editor(file).unwrap();
                            anchor.point.source == source
                                && !editor.selection_crosses_gap(
                                    documents,
                                    if anchor.split_side.is_some() {
                                        Layout::Split
                                    } else {
                                        Layout::Unified
                                    },
                                    source,
                                    offset,
                                    anchor.point.offset,
                                )
                        }));
                if local {
                    if let Some(editor) = self.editor_mut(file) {
                        editor.section_mouse(event, scroll_lines, documents)?;
                    }
                } else if self.needed(file).is_none()
                    && let Some((source, offset)) = hit
                {
                    if !self.has_text_selection() {
                        if self.source_revision(anchor.point.file, documents)
                            != Some(anchor.revision)
                        {
                            self.drag = None;
                            return Ok(true);
                        }
                        let head = anchor.point;
                        self.text_selection = Some(ProjectSelection::new(
                            anchor,
                            head,
                            zess_text::TextMode::Select,
                        ));
                        self.move_selection_head(documents, head);
                        self.execute_at_head(documents, TextCommand::Escape)?;
                    }
                    self.update_selection_sources(documents);
                    if self.has_text_selection() {
                        self.move_selection_head(
                            documents,
                            SelectionPoint {
                                file,
                                source,
                                offset,
                            },
                        );
                        self.execute_at_head(documents, TextCommand::Escape)?;
                        self.restore_source_selection(documents);
                    }
                }
            }
            return Ok(true);
        }
        let Some(area) = area else {
            return Ok(false);
        };
        match event.kind {
            MouseKind::ScrollUp => {
                self.scroll(
                    ScrollOrigin::Mouse,
                    Direction::Up,
                    scroll_lines,
                    area,
                    documents,
                );
            }
            MouseKind::ScrollDown => {
                self.scroll(
                    ScrollOrigin::Mouse,
                    Direction::Down,
                    scroll_lines,
                    area,
                    documents,
                );
            }
            MouseKind::Press | MouseKind::DoubleClick if !self.files.is_empty() => {
                self.cancel_hunk_jump();
                self.clear_text_selection(documents)?;
                self.drag = None;
                if let Some(position) = position {
                    let changed_file = self.active != position.file;
                    self.active = position.file;
                    let layout = self.effective_layout();
                    if let Some(row) = position.row.checked_sub(1)
                        && let Some(editor) = self.active_editor_mut()
                        && editor.fold_gutter_contains(event)
                        && editor.expand_section_row(layout, row)
                    {
                        if changed_file {
                            editor.goto_section_row(documents, layout, row, false);
                        }
                        self.enter_row = None;
                        self.cursor = ViewportCursor::Last(self.source_cursor(documents));
                        return Ok(true);
                    }
                    self.enter_row = Some(SectionEntry::Row(position.row.saturating_sub(1)));
                    let starts_drag = self
                        .active_editor()
                        .is_some_and(|editor| editor.section_hit(event, None).is_some());
                    if let Some(editor) = self.active_editor_mut()
                        && editor.section_mouse(event, scroll_lines, documents)?
                    {
                        if starts_drag {
                            self.drag =
                                self.active_source(documents).and_then(|(source, offset)| {
                                    Some(SelectionAnchor {
                                        point: SelectionPoint {
                                            file: position.file,
                                            source,
                                            offset,
                                        },
                                        split_side: self.active_editor()?.split_side(layout),
                                        revision: self.source_revision(position.file, documents)?,
                                    })
                                });
                        }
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
    pub(in crate::workbench) fn promote_git_project_selection(&mut self, target: TextTarget) {
        if !self.active_git_project() {
            return;
        }
        let Some(project) = self.git.as_mut().and_then(GitWorkspace::project_mut) else {
            return;
        };
        if project.has_text_selection() {
            return;
        }
        let Some(editor) = project.active_editor() else {
            return;
        };
        let layout = project.effective_layout();
        let split_side = editor.split_side(layout);
        let (source, view_id) = match target {
            TextTarget::Document(pane) if pane == editor.pane => {
                (SectionSource::Current, pane.view_id)
            }
            TextTarget::GitBaseline(pane) if pane == editor.pane => {
                (SectionSource::Baseline, BASELINE_VIEW)
            }
            _ => return,
        };
        let Some(text) = editor.section_source(&self.documents, source) else {
            return;
        };
        let view = text.view(view_id);
        if view.mode() == "insert" || view.selection_count() != 1 {
            return;
        }
        let anchor = text.selection_anchor(view_id);
        let cursor = view.selection().primary().cursor(text.rope().slice(..));
        if anchor == cursor
            || !editor.selection_crosses_gap(&self.documents, layout, source, anchor, cursor)
        {
            return;
        }
        let file = project.active;
        let anchor = SelectionAnchor {
            point: SelectionPoint {
                file,
                source,
                offset: anchor,
            },
            split_side,
            revision: project
                .source_revision(file, &self.documents)
                .expect("the selected source is loaded"),
        };
        let head = SelectionPoint {
            file,
            source,
            offset: cursor,
        };
        let mut selection = ProjectSelection::new(anchor, head, view.text_mode());
        selection.register = view.selected_register();
        project.text_selection = Some(selection);
        project.active_editor_mut().unwrap().set_section_selection(
            &mut self.documents,
            source,
            cursor,
            cursor,
            zess_text::TextMode::Normal,
        );
    }

    pub(in crate::workbench) fn git_project_selection_mode(&self) -> Option<&str> {
        if !self.active_git_project() {
            return None;
        }
        self.git.as_ref()?.project()?.selection_mode()
    }

    pub(super) fn git_project_dragging(&self) -> bool {
        self.git
            .as_ref()
            .and_then(GitWorkspace::project)
            .is_some_and(|project| project.drag.is_some())
    }

    pub(super) fn git_project_selection_command(
        &mut self,
        name: &str,
        effects: &mut Vec<Effect>,
    ) -> Result<bool> {
        let project = self
            .git
            .as_mut()
            .and_then(GitWorkspace::project_mut)
            .expect("selection commands require an active Project Diff");
        project.update_selection_sources(&self.documents);
        let command = TextCommand::parse(name);
        if let Some(command) = command
            && (command.requires_write()
                || matches!(command, TextCommand::Yank | TextCommand::YankToClipboard))
            && project
                .active_editor()
                .is_some_and(|editor| editor.cursor_on_fold_marker(&self.documents))
        {
            anyhow::bail!("move to a visible source line or expand the fold first");
        }
        let Some(selection) = &mut project.text_selection else {
            return Ok(false);
        };
        match command {
            Some(TextCommand::SelectMode) if selection.mode == zess_text::TextMode::Normal => {
                selection.mode = zess_text::TextMode::Select;
            }
            Some(
                TextCommand::Escape | TextCommand::SelectMode | TextCommand::CollapseSelection,
            ) => {
                project.clear_text_selection(&mut self.documents)?;
            }
            Some(TextCommand::Yank | TextCommand::YankToClipboard) => {
                let selected = project.selected_text(&self.documents);
                let (content, register) = match selected {
                    Ok(selected) => selected,
                    Err(error) => {
                        self.read_git_project(ProjectRead::Selection);
                        return Err(error);
                    }
                };
                if command == Some(TextCommand::YankToClipboard) {
                    effects.push(Effect::ClipboardWrite {
                        primary: false,
                        text: content,
                    });
                    effects.push(Effect::Notice("Clipboard write requested".into()));
                } else {
                    effects.extend(self.yank(register, vec![content])?);
                }
                self.git
                    .as_mut()
                    .unwrap()
                    .project_mut()
                    .unwrap()
                    .clear_text_selection(&mut self.documents)?;
            }
            Some(
                TextCommand::SelectRegister
                | TextCommand::Count0
                | TextCommand::Count1
                | TextCommand::Count2
                | TextCommand::Count3
                | TextCommand::Count4
                | TextCommand::Count5
                | TextCommand::Count6
                | TextCommand::Count7
                | TextCommand::Count8
                | TextCommand::Count9,
            ) => {
                return Ok(false);
            }
            Some(_) => anyhow::bail!(
                "command is unavailable with this Project Diff selection; press Escape to clear it"
            ),
            None if matches!(name, "write" | "write-quit" | "reload")
                || matches!(
                    ProjectDiffFoldCommand::parse(name),
                    Some(ProjectDiffFoldCommand::Next | ProjectDiffFoldCommand::Previous)
                ) =>
            {
                anyhow::bail!(
                    "command is unavailable with this Project Diff selection; press Escape to clear it"
                );
            }
            None => return Ok(false),
        }
        Ok(true)
    }

    pub(crate) fn take_git_selection_notice(&mut self) -> Option<&'static str> {
        let project = self.git.as_mut()?.project_mut()?;
        std::mem::take(&mut project.selection_cancelled)
            .then_some("File updated. Project Diff selection cleared.")
    }

    pub(in crate::workbench) fn cancel_git_project_hunk_jump(&mut self) {
        if let Some(project) = self.git.as_mut().and_then(GitWorkspace::project_mut) {
            project.cancel_hunk_jump();
        }
    }

    pub(in crate::workbench) fn cancel_project_entry(&mut self) {
        if let Some(project) = self.git.as_mut().and_then(GitWorkspace::project_mut)
            && matches!(
                project.enter_row,
                Some(SectionEntry::FirstChange(_) | SectionEntry::Symbol(..))
            )
        {
            project.enter_row = None;
        }
    }

    pub(super) fn poll_git_project_hunk_jump(&mut self) -> bool {
        let sidebar = self.git_sidebar_focused();
        if !sidebar && !self.active_git_project() {
            self.cancel_git_project_hunk_jump();
            return false;
        }
        let moved = self
            .git
            .as_mut()
            .and_then(GitWorkspace::project_mut)
            .and_then(|project| project.advance_hunk_jump(&mut self.documents, sidebar));
        let Some(kind) = moved else {
            self.read_git_project(ProjectRead::Hunk);
            return false;
        };
        self.focus_git_project_editor();
        self.sync_git_project_sidebar();
        self.activate_git_project();
        if let HunkJumpKind::Motion { navigation, .. } = kind {
            self.finish_navigation(navigation);
        }
        true
    }

    pub(in crate::workbench) fn submit_git_project_patch(&mut self, id: zess_protocol::RequestId) {
        if self.active_git_project()
            && let Some(project) = self.git.as_mut().and_then(GitWorkspace::project_mut)
            && let Some(jump) = &mut project.hunk_jump
            && let HunkJumpKind::Stage { pending } = &mut jump.kind
            && let Some(owner) = pending
                .iter_mut()
                .find(|owner| **owner == PatchSource::Submitting)
        {
            *owner = PatchSource::Command(id);
        }
    }

    pub(in crate::workbench) fn finish_git_project_patch(
        &mut self,
        source: PatchSource,
        applied: bool,
    ) -> bool {
        if let Some(project) = self.git.as_mut().and_then(GitWorkspace::project_mut)
            && let Some(jump) = &mut project.hunk_jump
            && let HunkJumpKind::Stage { pending } = &mut jump.kind
            && let Some(index) = pending.iter().position(|owner| *owner == source)
        {
            if !applied {
                project.cancel_hunk_jump();
                return false;
            }
            pending.swap_remove(index);
            return pending.is_empty() && self.poll_git_project_hunk_jump();
        }
        false
    }

    pub(super) fn begin_git_project_hunk_jump(&mut self, motion: HunkMotion) {
        let navigation = self.begin_jump();
        let sidebar_count = self
            .git_sidebar_focused()
            .then(|| std::mem::take(&mut self.page_count).value().unwrap_or(1));
        if let Some(project) = self.git.as_mut().and_then(GitWorkspace::project_mut) {
            project.begin_hunk_jump(motion, sidebar_count, navigation, &mut self.documents);
            self.poll_git_project_hunk_jump();
        }
    }
    pub(in crate::workbench) fn open_git_project_symbols(
        &mut self,
        state: &SessionSnapshot,
    ) -> Result<()> {
        anyhow::ensure!(
            self.git_sidebar_focused() || self.active_git_project(),
            "open a Project Diff to search its symbols"
        );
        self.update_git_project(state);
        let project = self
            .git
            .as_ref()
            .and_then(GitWorkspace::project)
            .context("wait for Git changes to finish loading")?;
        let targets = project.symbol_targets();
        self.focus_git_project_editor();
        self.pages.open_project_symbols(targets);
        Ok(())
    }

    pub(in crate::workbench) fn open_git_project_symbol(&mut self) -> Result<()> {
        let Some(((side, target), selected)) = self.pages.selected_project_symbol() else {
            return Ok(());
        };
        let side = *side;
        let git = self.git.as_mut().context("The Project Diff has changed")?;
        let project = git.project_mut().context("the Project Diff has changed")?;
        anyhow::ensure!(
            project.includes(side, target),
            "the file is no longer in the Project Diff"
        );
        project.pending_symbol = None;
        let request = ComparisonRequest {
            view_id: Some(project.view_id),
            side,
            target: target.clone(),
            intent: ComparisonIntent::Symbol {
                revision: project.revision(&target.path),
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
        self.pages.selected_project_symbol().is_some_and(
            |((current_side, current_target), current)| {
                *current_side == side && current_target == target && current == selected
            },
        )
    }

    fn refresh_project_symbol_search(&mut self, message: &str, effects: &mut Vec<Effect>) {
        let Some(project) = self.git.as_ref().and_then(GitWorkspace::project) else {
            return;
        };
        let targets = project.symbol_targets();
        let filter = self.pages.current_filter().cloned();
        self.pages.close(false);
        self.pages.open_project_symbols(targets);
        self.pages.filter(filter.as_ref());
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
            .and_then(GitWorkspace::project)
            .is_some_and(|project| {
                project.revision(&request.target.path) == revision
                    && request.view_id == Some(project.view_id)
                    && project.includes(request.side, &request.target)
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
            side: request.side,
            version,
            buffer: document.buffer_id,
            revision,
        };
        let key = (request.side, request.target);
        let project = self.git.as_mut().unwrap().project_mut().unwrap();
        project
            .changes
            .borrow_mut()
            .pending
            .retain(|_, read| read.key != key);
        self.finish_git_project_read(
            key,
            revision,
            GitComparisonOutcome::Document(document),
            workspace,
        );
        self.git
            .as_mut()
            .unwrap()
            .project_mut()
            .unwrap()
            .pending_symbol = Some(jump);
        self.finish_git_project_symbol(effects);
    }

    pub(in crate::workbench) fn finish_git_project_symbol(&mut self, effects: &mut Vec<Effect>) {
        let Some(jump) = self
            .git
            .as_mut()
            .and_then(GitWorkspace::project_mut)
            .and_then(|project| project.pending_symbol.take())
        else {
            return;
        };
        if !self.still_selects_symbol(jump.side, &jump.target, jump.selected) {
            return;
        }
        let project = self.git.as_mut().unwrap().project_mut().unwrap();
        let Some(file) = project.file(&jump.target.path).filter(|_| {
            project.revision(&jump.target.path) == jump.revision
                && project
                    .editors
                    .get(&(jump.side, jump.target.clone()))
                    .is_some_and(|editor| editor.pane.buffer_id == jump.buffer)
        }) else {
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
        if project.key(file).is_some_and(|key| key.0 != jump.side) {
            project.explicit_comparison = Some((jump.target.path.clone(), jump.side));
        }
        self.pages.close(false);
        if let Err(error) = self.sync_stack_pages() {
            effects.push(Effect::Notice(error.to_string()));
            return;
        }
        self.focus_git_project_editor();
        let navigation = self.begin_jump();
        if let Some(project) = self.git.as_mut().and_then(GitWorkspace::project_mut) {
            project.begin_entry(
                file,
                SectionEntry::Symbol(jump.selected.position.line, navigation),
            );
        }
        self.sync_git_project_sidebar();
        self.activate_git_project();
    }

    pub(in crate::workbench) fn extend_git_save_targets(&self, targets: &mut impl Extend<u64>) {
        let Some(git) = &self.git else {
            return;
        };
        targets.extend(
            git.changes
                .borrow()
                .sections
                .values()
                .filter_map(|section| {
                    let document = section.content.as_ref().ok()?;
                    if !matches!(document.comparison, GitComparison::Unstaged { .. }) {
                        return None;
                    }
                    let id = document.buffer_id;
                    self.documents
                        .text(id)
                        .is_none_or(|text| !text.readonly())
                        .then_some(id)
                }),
        );
    }

    pub(in crate::workbench) fn update_git_project(&mut self, state: &SessionSnapshot) {
        let Some(git) = &mut self.git else {
            return;
        };
        let Some(items) = git.pages.git_items() else {
            return;
        };
        let files = {
            let mut changes = git.changes.borrow_mut();
            changes.update_files(items, &self.documents);
            Rc::clone(&changes.files)
        };
        if !git.project_requested {
            return;
        }
        let mut previous = self.panes.as_ref().map(DocumentPanes::active);
        if git.projects.is_empty()
            && git.comparison_layer.is_none()
            && let Some(comparison) = git.comparison.take()
        {
            if comparison.target().0 == DiffSide::Staged {
                previous = git.previous.take().or(previous);
            }
            git.query = ComparisonQuery::Idle;
        }
        git.projects.entry(git.diff_layer).or_insert_with(|| {
            let view = previous.map_or_else(
                || host_view(state).map_or(1, |host| host.view_id),
                |pane| pane.view_id,
            );
            ProjectDiff::new(previous, view, &git.changes, git.pages.primary_item())
        });
        for (&id, project) in &mut git.projects {
            let first_load = !project.has_files();
            let primary = if first_load && id == git.diff_layer {
                git.pages.primary_item()
            } else {
                None
            };
            project.update_files(Rc::clone(&files), primary, &self.documents);
            if first_load
                && project.has_files()
                && let Some(position) = self.stack.layers.values().flatten().find_map(|layer| {
                    if let zess_protocol::workspace_view::LayerContent::ProjectDiff {
                        position, ..
                    } = &layer.content
                        && Some(layer.id) == id
                    {
                        Some(position)
                    } else {
                        None
                    }
                })
            {
                project.restore_position(position, &mut self.documents);
            }
        }
        for layer in self.stack.layers.values_mut().flatten() {
            let zess_protocol::workspace_view::LayerContent::ProjectDiff { buffer_ids, .. } =
                &mut layer.content
            else {
                continue;
            };
            // Retain offscreen worktrees across reconnects until the inventory removes them.
            buffer_ids.retain(|&id| {
                if self.documents.modified(id) != Some(false) {
                    return true;
                }
                let path = state
                    .buffers
                    .iter()
                    .find(|buffer| buffer.id == id)
                    .and_then(|buffer| {
                        let BufferKind::Text { path: Some(path) } = &buffer.kind else {
                            return None;
                        };
                        super::super::presentation::relative_title(path, &state.workspace_root)
                    });
                path.is_none_or(|path| {
                    files
                        .iter()
                        .any(|file| file.path == path && file.worktree.is_some())
                })
            });
        }
        self.activate_git_project();
        self.read_git_project(ProjectRead::Active);
    }

    pub(super) fn toggle_git_project_comparison(
        &mut self,
        side: DiffSide,
        state: &SessionSnapshot,
    ) -> Result<()> {
        self.update_git_project(state);
        let project = self
            .git
            .as_mut()
            .and_then(GitWorkspace::project_mut)
            .context("open a Project Diff to show the file comparison")?;
        project.toggle_comparison(side, &mut self.documents)?;
        self.activate_git_project();
        self.read_git_project(ProjectRead::Active);
        self.focus_git_project_editor();
        Ok(())
    }

    pub(super) fn git_project_hunk_command(
        &mut self,
        action: HunkAction,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<bool> {
        let selected = self.git_has_selection(state);
        let git = self
            .git
            .as_mut()
            .expect("the Project Diff belongs to a Git workspace");
        let project = git.project_mut().expect("the Project Diff is active");
        if project.update_selection_sources(&self.documents) || project.selection_cancelled {
            return Ok(true);
        }
        if action == HunkAction::Stage
            && !selected
            && matches!(
                project.hunk_jump.as_ref().map(|jump| &jump.kind),
                Some(HunkJumpKind::Stage { .. })
            )
        {
            return Ok(true);
        }
        if let Some(motion) = &project.navigation {
            ensure!(
                !selected && !motion.is_selecting(),
                "wait for the selected Git comparison to finish"
            );
        }
        if let Some(selection) = &project.text_selection {
            project.ensure_selection_head_ready(selection)?;
        }
        let ProjectPatch {
            documents,
            changes,
            outcome,
        } = ProjectPatch::selected(git, action, &self.documents)?;
        if action == HunkAction::Restore {
            ensure!(!documents.is_empty(), "select unstaged changes to restore");
            for (editor, hunks) in documents {
                restore_project_hunk(
                    &hunks,
                    editor,
                    &mut self.documents,
                    git.pages.subscription(),
                    effects,
                )?;
            }
            let project = git.project_mut().unwrap();
            project.clear_text_selection(&mut self.documents)?;
            project.cancel_hunk_jump();
            return Ok(true);
        }

        let command = if changes.is_empty() {
            None
        } else {
            self.documents.check_index_write()?;
            let subscription_id = git
                .pages
                .subscription()
                .context("Git sidebar is disconnected")?;
            Some(project_change_command(subscription_id, changes))
        };
        let mut pending = Vec::new();
        for (editor, hunks) in documents {
            hunks.stage(editor, &mut self.documents)?;
            pending.push(PatchSource::Document(editor.pane.buffer_id));
        }
        if let Some(command) = command {
            effects.push(Effect::Command(command));
            pending.push(PatchSource::Submitting);
        }
        let project = git
            .project_mut()
            .expect("the Project Diff owns the patch selection");
        if let PatchOutcome::Advance(target) = outcome {
            let ready = pending.is_empty();
            project.prepare_patch_jump(&self.documents, pending, target);
            if selected || project.has_text_selection() {
                project.drag = None;
                project.text_selection = None;
                if let Some(editor) = project.active_editor_mut() {
                    editor.clear_patch_selection(&mut self.documents);
                }
            }
            if ready {
                self.poll_git_project_hunk_jump();
            }
        } else {
            project.cancel_hunk_jump();
        }
        Ok(true)
    }

    pub(in crate::workbench) fn jump_git_project(&mut self, state: &SessionSnapshot) -> Result<()> {
        if self.reveal_git_target(false, state)? {
            self.select_git_project_file(state);
        }
        Ok(())
    }

    pub(in crate::workbench) fn project_navigation_pane(&self) -> Option<DocumentPane> {
        let project = self.git.as_ref()?.project()?;
        self.panes.as_ref()?.get(project.view_id)
    }

    pub(super) fn enter_git_project_file(&mut self, state: &SessionSnapshot) -> Result<()> {
        let navigation = self.begin_jump();
        self.reveal_git_target(true, state)?;
        self.select_git_project_file(state);
        self.focus_git_project_editor();
        if let Some(project) = self.git.as_mut().and_then(GitWorkspace::project_mut)
            && !project.files.is_empty()
        {
            project.begin_entry(project.active, SectionEntry::FirstChange(navigation));
            self.activate_git_project();
        }
        Ok(())
    }

    pub(super) fn select_git_project_file(&mut self, state: &SessionSnapshot) {
        let git = self.git.as_mut().unwrap();
        let layer = git.diff_layer;
        if git.project().is_some() {
            self.select_project_item(layer, None);
        } else {
            git.project_requested = true;
            self.update_git_project(state);
        }
    }

    fn git_sidebar_workspace(&self) -> Option<&GitWorkspace> {
        let git = self.git.as_ref()?;
        if !self.git_sidebar_focused() || !git.project()?.visible {
            return None;
        }
        if let Some(sidebar) = git.sidebar_layer
            && Some(self.git_sidebar_target(sidebar)?) != git.diff_layer
        {
            return None;
        }
        Some(git)
    }

    pub(super) fn scroll_git_preview(&mut self, direction: Direction, count: usize) {
        let Some(git) = self.git_sidebar_workspace() else {
            return;
        };
        let project = git.project().unwrap();
        let Some(area) = project.area else {
            return;
        };
        if self
            .maximized_pane()
            .is_some_and(|pane| pane.view_id != project.view_id)
        {
            return;
        }
        let project = self.git.as_mut().unwrap().project_mut().unwrap();
        project.scroll(
            ScrollOrigin::Sidebar,
            direction,
            count,
            area,
            &mut self.documents,
        );
    }

    pub(in crate::workbench) fn begin_git_filter(&mut self) -> Option<GitFilterSelection> {
        let layer = self.git_sidebar_workspace()?.diff_layer;
        let project = self.git.as_mut()?.project_mut()?;
        project.cancel_hunk_jump();
        Some(GitFilterSelection {
            layer,
            item: project.selection(),
        })
    }

    pub(in crate::workbench) fn git_filter_selection(&self) -> Option<GitFilterSelection> {
        if !matches!(self.prompt, Some(PromptTarget::Filter { .. })) {
            self.git.as_ref()?.pages.current_filter()?;
        }
        let git = self.git_sidebar_workspace()?;
        Some(GitFilterSelection {
            layer: git.diff_layer,
            item: git.pages.primary_item().map(str::to_owned),
        })
    }

    pub(in crate::workbench) fn follow_git_filter(&mut self, previous: Option<GitFilterSelection>) {
        if let Some(previous) = previous
            && let Some(git) = self.git_sidebar_workspace()
            && git.diff_layer == previous.layer
            && git.pages.primary_item() != previous.item.as_deref()
        {
            self.select_project_item(previous.layer, None);
        }
    }

    pub(in crate::workbench) fn restore_git_filter(&mut self, origin: &GitFilterSelection) {
        self.select_project_item(origin.layer, origin.item.as_deref());
    }

    fn select_project_item(&mut self, layer: Option<u64>, original: Option<&str>) {
        let git = self.git.as_mut().unwrap();
        if let Some(project) = git.projects.get_mut(&layer)
            && let Some(file) = original
                .and_then(|id| project.find(id))
                .or_else(|| git.pages.primary_item().and_then(|id| project.find(id)))
            && file != project.active
        {
            project.jump(file);
            self.activate_git_project();
            self.read_git_project(ProjectRead::Active);
        }
    }

    pub(super) fn read_git_project(&mut self, scope: ProjectRead) {
        const MAX_PENDING: usize = 4;

        let maximized = self.maximized_pane();
        let Some(git) = &mut self.git else {
            return;
        };
        let Some(subscription_id) = git.pages.subscription() else {
            return;
        };
        // Leave room for a foreground request when the user selects another file.
        let limit = match scope {
            ProjectRead::Viewport => MAX_PENDING - 1,
            _ => MAX_PENDING,
        };
        while git.changes.borrow().pending.len() < limit {
            let key = git
                .project()
                .into_iter()
                .chain(git.projects.iter().filter_map(|(id, project)| {
                    (*id != git.diff_layer && project.visible).then_some(project)
                }))
                .find_map(|project| match scope {
                    ProjectRead::Active => project.next_read(project.active),
                    ProjectRead::Hunk => project
                        .navigation
                        .as_ref()
                        .map(|navigation| navigation.path.file)
                        .or_else(|| {
                            project
                                .hunk_jump
                                .as_ref()
                                .filter(|jump| !jump.kind.awaiting_patch())
                                .map(|jump| jump.file)
                        })
                        .and_then(|file| project.next_read(file)),
                    ProjectRead::Selection => project.selection_read(),
                    ProjectRead::Viewport => {
                        if maximized.is_some_and(|pane| pane.view_id != project.view_id) {
                            return None;
                        }
                        project.viewport_read(&self.documents)
                    }
                });
            let Some(key) = key else {
                break;
            };
            let mut changes = git.changes.borrow_mut();
            changes.next_request_id += 1;
            let request_id = changes.next_request_id;
            git.pages
                .request_project_comparison(subscription_id, request_id, key.0, key.1.clone());
            let revision = changes.revision(&key.1.path);
            changes
                .pending
                .insert(request_id, PendingComparison { key, revision });
        }
    }

    pub(super) fn sync_git_project_sidebar(&mut self) {
        let layer = self.git.as_ref().and_then(|git| git.diff_layer);
        self.sync_git_sidebars(layer);
    }

    fn sync_git_sidebars(&mut self, layer: Option<u64>) {
        let area = self.editor_area(self.width, self.editor.source_height(self.height));
        let Some(git) = &mut self.git else {
            return;
        };
        let Some(id) = git.projects.get(&layer).and_then(ProjectDiff::selection) else {
            return;
        };
        if layer.is_none() {
            git.pages.select_git_sidebar_item(&id);
            return;
        }
        for (&view, layers) in &mut self.stack.layers {
            for sidebar in layers {
                let workspace_view::LayerContent::GitSidebar { target, position } =
                    &mut sidebar.content
                else {
                    continue;
                };
                if *target != layer {
                    continue;
                }
                if Some(sidebar.id) == git.sidebar_layer {
                    git.pages.select_git_sidebar_item(&id);
                } else if let Some((_, rect)) = self
                    .panes
                    .as_ref()
                    .unwrap()
                    .rectangles(area)
                    .into_iter()
                    .find(|(pane, _)| pane.view_id == view)
                {
                    let height = u16::try_from(rect.height)
                        .expect("the sidebar fits the terminal height")
                        + 1;
                    git.pages
                        .select_git_sidebar_item_at(&id, height, Some(position));
                }
            }
        }
    }

    pub(in crate::workbench) fn activate_git_project(&mut self) -> bool {
        let Some(git) = &mut self.git else {
            return false;
        };
        let mut changed = false;
        let mut arrived = Vec::new();
        for project in git.projects.values_mut().filter(|project| project.visible) {
            if let Some(navigation) = project.enter(&mut self.documents) {
                changed = true;
                if matches!(navigation, CursorNavigation::Jump { .. }) {
                    arrived.push(navigation);
                }
            }
            let Some(editor) = project.active_editor() else {
                continue;
            };
            let pane = editor.pane;
            let layout = self
                .panes
                .get_or_insert_with(|| DocumentPanes::new(pane.view_id, pane.buffer_id));
            layout.set_buffer(pane.view_id, pane.buffer_id);
            let pages = if layout.active().view_id == pane.view_id {
                Some(&mut self.pages)
            } else {
                self.other_pages.get_mut(&pane.view_id)
            };
            if let Some(pages) = pages {
                pages.set_source_buffer(Some(pane.buffer_id));
            }
        }
        for navigation in arrived {
            self.finish_navigation(navigation);
        }
        changed
    }

    pub(in crate::workbench) fn complete_project_comparison(
        &mut self,
        request_id: u64,
        outcome: GitComparisonOutcome,
        workspace: &str,
    ) {
        let Some(git) = &self.git else {
            return;
        };
        let Some(PendingComparison { key, revision }) =
            git.changes.borrow_mut().pending.remove(&request_id)
        else {
            return;
        };
        if git.changes.borrow().revision(&key.1.path) != revision {
            return;
        }
        self.finish_git_project_read(key, revision, outcome, workspace);
    }

    fn finish_git_project_read(
        &mut self,
        key: ComparisonKey,
        revision: u64,
        outcome: GitComparisonOutcome,
        workspace: &str,
    ) {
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
        let git = self.git.as_mut().unwrap();
        let content = match outcome {
            GitComparisonOutcome::Unavailable(reason) => Err(reason),
            GitComparisonOutcome::Document(document) => {
                self.documents.open(document.buffer_id);
                Ok(document)
            }
            GitComparisonOutcome::Symbol { .. } => return,
        };
        let section = CachedSection {
            revision,
            loading_deadline: Instant::now() + LOADING_DELAY,
            content,
            lines: comparison_lines,
        };
        for project in git.projects.values_mut() {
            if let Ok(document) = &section.content
                && let Some(file) = project.file(&key.1.path)
                && project.displayed_comparison_key(file).as_ref() == Some(&key)
                && project.editors.get(&key).is_some_and(|editor| {
                    editor.pane.buffer_id != document.buffer_id
                        && editor.section_geometry_available(&self.documents)
                })
            {
                let editor = project
                    .editors
                    .remove(&key)
                    .expect("the displayed comparison has an editor");
                project.retained.insert(key.1.path.clone(), editor);
            }
            project.update_editor(&key, &section);
        }
        git.changes.borrow_mut().sections.insert(key, section);
        self.activate_git_project();
        self.read_git_project(ProjectRead::Active);
        self.read_git_project(ProjectRead::Hunk);
        self.read_git_project(ProjectRead::Selection);
    }

    pub(super) fn git_project_mouse(
        &mut self,
        event: &MouseEvent,
        scroll_lines: usize,
    ) -> Result<bool> {
        let Some(git) = &self.git else {
            return Ok(false);
        };
        let maximized = self.maximized_pane();
        let layer = if matches!(event.kind, MouseKind::ScrollUp | MouseKind::ScrollDown) {
            let Some((&id, _)) = git.projects.iter().find(|(_, project)| {
                project.visible
                    && maximized.is_none_or(|pane| pane.view_id == project.view_id)
                    && project
                        .area
                        .is_some_and(|area| area.contains(event.column.into(), event.row.into()))
            }) else {
                return Ok(false);
            };
            id
        } else if self.git_diff_visible() {
            git.diff_layer
        } else {
            return Ok(false);
        };
        let Some(project) = git.projects.get(&layer) else {
            return Ok(false);
        };
        let view_id = project.view_id;
        if maximized.is_some_and(|pane| pane.view_id != view_id) || !self.project_diff_pane(view_id)
        {
            return Ok(false);
        }
        let git = self.git.as_mut().unwrap();
        let project = git.projects.get_mut(&layer).unwrap();
        if !project.mouse(event, scroll_lines, &mut self.documents)? {
            return Ok(false);
        }
        self.sync_git_sidebars(layer);
        self.activate_git_project();
        self.read_git_project(ProjectRead::Active);
        self.read_git_project(ProjectRead::Selection);
        if matches!(event.kind, MouseKind::Press | MouseKind::DoubleClick) {
            self.focus_git_sidebar(false);
            self.focus_pane(view_id);
        }
        Ok(true)
    }

    #[expect(
        clippy::similar_names,
        reason = "content is the StatusContent field of the StatusContext being built"
    )]
    pub(in crate::workbench) fn render_git_project(
        &mut self,
        view_id: u64,
        frame: &mut Frame,
        area: PreviewArea,
        focused: bool,
        state: &SessionSnapshot,
    ) {
        let active_pane = self.active_pane();
        let prefetch = !self.terminal_unfocused && !self.modal_input_active();
        let layer = self.stack_top(view_id);
        let git = self.git.as_mut().unwrap();
        let project = git
            .projects
            .get_mut(&layer.filter(|_| git.diff_layer.is_some()))
            .expect("the pane displays a live project diff");
        let config = self.editor.catalog().map(|catalog| &catalog.status);
        project.render(
            frame,
            area,
            &mut self.documents,
            focused,
            &git.pages,
            (state, config, &mut self.statuslines),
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
                } else if editor.is_some() {
                    (
                        self.documents.mode(buffer_id, view_id).unwrap_or("normal"),
                        self.documents.position(buffer_id, view_id),
                        self.documents
                            .selection_count(buffer_id, view_id)
                            .unwrap_or(1),
                    )
                } else {
                    ("normal", None, 0)
                };
            let (view, _, options) =
                text_view_options(state, DocumentPane { view_id, buffer_id }, config);
            let content = position.map_or(StatusContent::None, |position| {
                let deleted = state
                    .buffers
                    .iter()
                    .any(|buffer| buffer.id == buffer_id && buffer.deleted);
                StatusContent::text(position, selection_count, deleted)
            });
            let context = StatusContext {
                kind: "text".into(),
                title: project.comparison_title(target).into_owned(),
                view_id,
                buffer_id,
                active: focused,
                modified: editor
                    .and_then(DiffEditor::worktree_pane)
                    .and_then(|pane| self.documents.modified(pane.buffer_id))
                    .unwrap_or(false),
                width: area.width,
                mode: Some(project.selection_mode().unwrap_or(mode).into()),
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
        if prefetch
            && (active_pane.is_some_and(|pane| pane.view_id == view_id)
                || self.git_sidebar_focused())
        {
            self.read_git_project(ProjectRead::Viewport);
        }
    }
}
