use zess_git::{DiffSide, DiffTarget, IndexSnapshot};
use zess_plugin::{IndexRepresentation, SelectedLines, SourceRevision};
use zess_protocol::resource::{GitComparison, GitComparisonOutcome, GitComparisonUnavailable};
use zess_protocol::workspace_view::layout::SplitRatio;
use zess_ui::Frame;

use super::{presentation::add_subframe, *};
use crate::pages::live_diff::{
    BASELINE_VIEW, ComparisonLines, Editor as DiffEditor, FileViewport, Layout, SectionSource,
};
use crate::statusline::loading_text;

mod jumps;
mod project;
mod stack;

use crate::pages::SymbolSelection;
pub(super) use jumps::GitJump;
pub(super) use project::GitFilterSelection;
use project::{GitChanges, ProjectDiff, ProjectRead};

const fn sidebar_ratio(side: Direction) -> SplitRatio {
    match side {
        Direction::Left => SplitRatio::new(1, 3),
        Direction::Right => SplitRatio::new(3, 1),
        Direction::Up | Direction::Down => SplitRatio::EQUAL,
    }
}

fn apply_sidebar_background(frame: &mut Frame, area: PreviewArea) {
    let Some(background) = frame
        .styles
        .get("ui.sidebar")
        .and_then(|style| style.background)
    else {
        return;
    };
    frame.rows.resize_with(area.height, Default::default);
    for row in &mut frame.rows {
        if row.spans.is_empty() {
            row.spans
                .push(presentation::span(" ".repeat(area.width), "ui.sidebar"));
            continue;
        }
        for span in &mut row.spans {
            let Some(base) = &mut span.base_style else {
                span.base_style = Some("ui.sidebar".into());
                continue;
            };

            // Matches already use the base for their path or status role.
            let mut style = crate::style::resolve_in(base, &frame.styles);
            if style.background.is_none() {
                style.background = Some(background);
                *base = format!("ui.sidebar.base.{base}");
                frame.styles.insert(base.clone(), style);
            }
        }
    }
}

fn comparison_message(reason: &GitComparisonUnavailable) -> &str {
    match reason {
        GitComparisonUnavailable::Binary => "Binary file",
        GitComparisonUnavailable::Failed { error } => &error.message,
    }
}

enum ComparisonIntent {
    Open,
    Jump {
        layer: u64,
    },
    Reconnect,
    Refresh,
    Symbol {
        revision: u64,
        selected: SymbolSelection,
    },
}

struct ComparisonRequest {
    view_id: Option<u64>,
    side: DiffSide,
    target: DiffTarget,
    intent: ComparisonIntent,
}

#[derive(Default)]
enum ComparisonQuery {
    #[default]
    Idle,
    Reading(ComparisonRequest),
    Invalidated(ComparisonRequest),
    PreparingJump(ComparisonRequest, Box<DiffEditor>),
}

impl ComparisonQuery {
    const fn jump_layer(&self) -> Option<u64> {
        let request = match self {
            Self::Idle => return None,
            Self::Reading(request)
            | Self::Invalidated(request)
            | Self::PreparingJump(request, _) => request,
        };
        match request.intent {
            ComparisonIntent::Jump { layer } => Some(layer),
            _ => None,
        }
    }
}

pub(super) enum CursorHunk {
    Exact(DiffSide),
    Overlap,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PatchSource {
    Submitting,
    Document(u64),
    Command(zess_protocol::RequestId),
}

pub(super) struct GitWorkspace {
    pub(super) pages: Pages,
    visible: bool,
    focused: bool,
    query: ComparisonQuery,
    comparison: Option<DiffEditor>,
    comparison_layer: Option<u64>,
    changes: std::rc::Rc<std::cell::RefCell<GitChanges>>,
    project_requested: bool,
    sidebar_layer: Option<u64>,
    diff_layer: Option<u64>,
    projects: BTreeMap<Option<u64>, ProjectDiff>,
    previous: Option<DocumentPane>,
}

impl GitWorkspace {
    fn new(mut pages: Pages, visible: bool) -> Self {
        pages.set_source_buffer(None);
        pages.open("git-sidebar", json!({}));
        pages.set_focused(visible);
        Self {
            pages,
            visible,
            focused: visible,
            query: ComparisonQuery::Idle,
            comparison: None,
            comparison_layer: None,
            changes: std::rc::Rc::default(),
            project_requested: visible,
            sidebar_layer: None,
            diff_layer: None,
            projects: BTreeMap::new(),
            previous: None,
        }
    }

    fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
        self.pages.set_focused(focused);
    }

    fn area(&self, width: u16, height: u16) -> Option<PreviewArea> {
        if !self.visible || self.sidebar_layer.is_some() || width < 3 {
            return None;
        }
        Some(PreviewArea {
            width: sidebar_ratio(Direction::Left).first_size(usize::from(width) - 1),
            ..document_area(width, height)
        })
    }

    fn project(&self) -> Option<&ProjectDiff> {
        self.projects.get(&self.diff_layer)
    }

    fn project_mut(&mut self) -> Option<&mut ProjectDiff> {
        self.projects.get_mut(&self.diff_layer)
    }

    fn invalidate_comparisons(&mut self, paths: Option<&[String]>) {
        self.changes.borrow_mut().invalidate(paths);
        for project in self.projects.values_mut() {
            project.invalidate_comparisons(paths);
        }
    }

    fn active_editor(&self, pane: DocumentPane) -> Option<&DiffEditor> {
        if let Some(project) = self
            .project()
            .filter(|project| project.visible && project.view_id == pane.view_id)
        {
            return project.active_editor();
        }
        self.comparison
            .as_ref()
            .filter(|editor| editor.pane == pane)
    }

    fn active_editor_mut(&mut self, pane: DocumentPane) -> Option<&mut DiffEditor> {
        if let Some(project) = self
            .projects
            .get_mut(&self.diff_layer)
            .filter(|project| project.visible && project.view_id == pane.view_id)
        {
            return project.active_editor_mut();
        }
        self.comparison
            .as_mut()
            .filter(|editor| editor.pane == pane)
    }

    fn read_comparison(&mut self, request: ComparisonRequest) {
        if let ComparisonIntent::Symbol { selected, .. } = request.intent {
            self.pages
                .open_git_symbol(request.side, request.target.clone(), selected.source);
        } else {
            self.pages
                .open_git_comparison(request.side, request.target.clone());
        }
        self.query = ComparisonQuery::Reading(request);
    }
}

struct GitSourceSelection<'a> {
    text: &'a zess_text::TextBuffer,
    view: u64,
    source: SourceRevision,
    projected: Option<std::ops::Range<usize>>,
    target: TextTarget,
}

impl Workbench {
    fn git_source_selection(&self) -> Result<GitSourceSelection<'_>> {
        let git = self.git.as_ref().context("No active Git comparison")?;
        let pane = self.active_pane().context("No active Git pane")?;
        let editor = git
            .active_editor(pane)
            .context("No Git source text available")?;
        let (side, target) = editor.target();
        ensure!(
            editor.section_layout_ready(&self.documents)
                && editor.baseline_confirmed()
                && !git.pages.git_path_pending(&target.path)
                && !self.documents.is_staging(editor.pane.buffer_id),
            "Wait for the Git comparison to finish"
        );
        let project = git
            .project()
            .filter(|project| project.visible && project.view_id == pane.view_id);
        let (source, projected) = if let Some(project) = project {
            project.source_selection(editor, &self.documents)?
        } else {
            ensure!(
                matches!(git.query, ComparisonQuery::Idle),
                "Wait for the Git comparison to finish"
            );
            (editor.cursor_source_line(&self.documents)?.0, None)
        };
        let text = editor
            .section_source(&self.documents, source)
            .context("No text on the selected side of the comparison")?;
        let (target, view, source) = match source {
            SectionSource::Baseline => {
                let head = project.and_then(ProjectDiff::combined_head);
                let target = head.unwrap_or(target);
                let path = target
                    .original_path
                    .as_deref()
                    .unwrap_or(&target.path)
                    .into();
                let source = if side == DiffSide::Staged || head.is_some() {
                    SourceRevision::Head { path }
                } else {
                    SourceRevision::Index {
                        path,
                        representation: IndexRepresentation::Worktree,
                    }
                };
                (TextTarget::GitBaseline(editor.pane), BASELINE_VIEW, source)
            }
            SectionSource::Current => {
                let path = target.path.clone().into();
                let source = match side {
                    DiffSide::Staged => SourceRevision::Index {
                        path,
                        representation: IndexRepresentation::Blob,
                    },
                    DiffSide::Unstaged => SourceRevision::Document { path },
                };
                (
                    TextTarget::Document(editor.pane),
                    editor.pane.view_id,
                    source,
                )
            }
        };
        Ok(GitSourceSelection {
            text,
            view,
            source,
            projected,
            target,
        })
    }

    pub(super) fn git_selected_lines(&self) -> Result<SelectedLines> {
        let selection = self.git_source_selection()?;
        selection
            .text
            .selected_lines(selection.view, selection.source, selection.projected)
    }

    pub(super) fn copy_git_line_range(&mut self, effects: &mut Vec<Effect>) -> Result<()> {
        let selection = self.git_source_selection()?;
        let path = selection.source.path().to_string_lossy();
        let effect = selection
            .text
            .copy_line_range(selection.view, &path, selection.projected)?;
        self.text_effect(selection.target, effect, effects);
        Ok(())
    }

    pub(super) fn git_patch_covers_file(&self, action: &CommandAction) -> Option<bool> {
        let CommandAction::ApplyPagePatch {
            subscription_id,
            request,
        } = action
        else {
            return None;
        };
        let git = self.git.as_ref()?;
        if git.pages.subscription() != Some(*subscription_id) {
            return None;
        }
        if let Some(project) = git.project() {
            return project.covers_staged_hunks(request);
        }
        git.comparison.as_ref()?.covers_staged_hunks(request)
    }

    pub(super) fn request_git_worktree_recovery(&self) {
        let subscription = self
            .git
            .as_ref()
            .and_then(|git| git.pages.subscription())
            .or_else(|| self.git_gutter_subscription_id())
            .or_else(|| self.pages.subscription())
            .or_else(|| self.other_pages.values().find_map(Pages::subscription));
        if let Some(subscription) = subscription {
            self.pages.request_git_worktree(subscription);
        }
    }

    pub(super) fn refresh_open_git_project(&mut self, state: &SessionSnapshot) {
        if self.git.as_ref().is_some_and(|git| git.project().is_some()) {
            self.update_git_project(state);
        }
    }

    pub(super) fn prune_saved_git_worktree_comparisons(&mut self, state: &SessionSnapshot) {
        if self
            .git
            .as_ref()
            .and_then(GitWorkspace::project)
            .is_some_and(|project| project.has_clean_retained_worktree(&self.documents))
        {
            self.update_git_project(state);
        }
    }

    pub(super) fn apply_git_worktree_changes(&mut self, changes: &GitWorktreeChanges) -> bool {
        if changes.inventory.is_some() {
            self.refresh_git_file_views();
        }
        if matches!(changes.inventory, Some(GitWorktreeChange::Resynchronized)) {
            self.invalidate_git_sidebar_comparison(None);
        } else if !changes.comparisons.is_empty() {
            self.invalidate_git_sidebar_comparison(Some(&changes.comparisons));
        }
        changes.inventory.is_some() || !changes.comparisons.is_empty()
    }

    pub(super) fn refresh_git_file_views(&mut self) {
        self.pages.refresh_git_files();
        for pages in self.other_pages.values_mut() {
            pages.refresh_git_files();
        }
        if let Some(git) = &mut self.git {
            git.pages.refresh_git_files();
        }
    }

    fn visible_git(&self) -> Option<&GitWorkspace> {
        self.git
            .as_ref()
            .filter(|_| self.fullscreen_pane().is_none())
    }

    pub(super) fn git_sidebar_focused(&self) -> bool {
        self.visible_git()
            .is_some_and(|git| git.visible && git.focused)
    }

    pub(super) fn focused_sidebar_layer(&self) -> Option<u64> {
        self.visible_git()
            .filter(|git| git.visible && git.focused)?
            .sidebar_layer
    }

    pub(super) fn focus_git_sidebar(&mut self, focused: bool) {
        if let Some(git) = &self.git
            && git.sidebar_layer.is_some()
            && (focused || self.git_sidebar_focused())
        {
            let layer = if focused {
                git.sidebar_layer
            } else {
                git.diff_layer
            };
            if let Some(id) = layer
                && let Some(view) = self.stack_layer_view(id)
                && self.stack_top(view) == Some(id)
            {
                self.focus_pane(view);
            }
        }
        if let Some(git) = &mut self.git
            && git.focused != focused
        {
            git.set_focused(focused);
            self.page_count.clear();
            self.clipboard = None;
        }
    }

    pub(super) fn git_sidebar_subscription(&self, id: u64) -> bool {
        self.git.as_ref().and_then(|git| git.pages.subscription()) == Some(id)
    }

    pub(super) fn reading_git_worktree(&self, path: &str) -> bool {
        if let Some(git) = &self.git
            && !git.projects.is_empty()
        {
            return git.changes.borrow().reading_worktree(path);
        }
        matches!(
            self.git.as_ref().map(|git| &git.query),
            Some(ComparisonQuery::Reading(request) | ComparisonQuery::Invalidated(request))
                if request.side == DiffSide::Unstaged
                    && request.target.path == path
                    && !matches!(request.intent, ComparisonIntent::Symbol { .. })
        )
    }

    pub(super) fn editor_area(&self, width: u16, height: u16) -> PreviewArea {
        let area = document_area(width, height);
        let Some(sidebar) = self.visible_git().and_then(|git| git.area(width, height)) else {
            return area;
        };
        let x = sidebar.width + 1;
        PreviewArea {
            x,
            width: area.width - x,
            ..area
        }
    }

    pub(super) fn render_host_git_sidebar(&mut self, frame: &mut Frame) {
        if let Some(git) = &self.git
            && let Some(area) = git.area(frame.width, frame.height)
        {
            self.render_git_sidebar(frame, area, 0);
        }
    }

    pub(super) fn render_git_sidebar(
        &mut self,
        frame: &mut Frame,
        area: PreviewArea,
        view_id: u64,
    ) {
        let id = self.stack_top(view_id);
        let previous = self.git.as_ref().and_then(|git| {
            if id == git.sidebar_layer {
                return None;
            }
            git.pages.git_sidebar_position()
        });
        if let Some(layer) = self
            .stack
            .layers
            .get(&view_id)
            .and_then(|layers| layers.last())
            && let zess_protocol::workspace_view::LayerContent::GitSidebar { position, .. } =
                &layer.content
            && previous.is_some()
        {
            self.git
                .as_mut()
                .unwrap()
                .pages
                .restore_git_sidebar_position(position);
        }
        let git = self
            .git
            .as_mut()
            .expect("the sidebar owns a Git subscription");
        let mut part = Frame {
            width: u16::try_from(area.width).expect("the Git sidebar fits the terminal width"),
            height: u16::try_from(area.height).expect("the sidebar fits the terminal height") + 1,
            styles: std::mem::take(&mut frame.styles),
            ..Frame::default()
        };
        let focused = git.focused && id == git.sidebar_layer;
        if id == git.sidebar_layer {
            git.pages.resize(part.width, part.height);
        }
        git.pages.render(
            &mut part,
            self.editor.catalog().map(|catalog| &catalog.status),
            &mut self.statuslines,
            focused,
        );
        apply_sidebar_background(&mut part, area);
        if let Some(position) = previous {
            git.pages.restore_git_sidebar_position(&position);
        }
        add_subframe(frame, area, part, focused);
    }

    pub(super) fn comparison_surface(
        &self,
        pane: DocumentPane,
        layer: Option<u64>,
    ) -> Option<PaneSurface> {
        let git = self.git.as_ref()?;
        if git
            .projects
            .get(&layer.filter(|_| git.diff_layer.is_some()))
            .is_some_and(|project| project.visible && project.view_id == pane.view_id)
        {
            return Some(PaneSurface::ProjectDiff);
        }
        if git
            .comparison
            .as_ref()
            .is_some_and(|editor| editor.pane == pane)
        {
            return Some(PaneSurface::Comparison);
        }
        (layer.is_some() && git.comparison_layer == layer).then_some(PaneSurface::PendingComparison)
    }

    pub(super) fn git_comparison_pane(&self, pane: DocumentPane) -> bool {
        matches!(
            self.pane_surface(pane.view_id),
            PaneSurface::ProjectDiff | PaneSurface::Comparison
        )
    }

    pub(super) fn git_project_document(&self, pane: DocumentPane) -> Option<DocumentPane> {
        let project = self
            .git
            .as_ref()?
            .project()
            .filter(|project| project.view_id == pane.view_id)?;
        if project.awaiting_replacement() {
            return None;
        }
        project
            .active_editor()
            .map(|editor| editor.pane)
            .filter(|pane| self.documents.text(pane.buffer_id).is_some())
    }

    fn comparison_workspace_buffer(&self, state: &SessionSnapshot) -> Option<u64> {
        self.git
            .as_ref()
            .and_then(|git| {
                git.project()
                    .and_then(|project| project.previous)
                    .or(git.previous)
            })
            .map(|pane| pane.buffer_id)
            .filter(|id| state.workspace.buffers.contains(id))
            .or(state.workspace.current)
            .or_else(|| host_view(state).map(|view| view.buffer_id))
    }

    pub(super) fn persistent_git_panes(&self, state: &SessionSnapshot) -> Option<DocumentPanes> {
        let mut panes = self.panes.clone()?;
        if let Some(buffer) = self.comparison_workspace_buffer(state) {
            for pane in panes.panes() {
                if self.comparison_documents.contains(&pane.buffer_id) {
                    panes.set_buffer(pane.view_id, buffer);
                }
            }
        }
        Some(panes)
    }

    pub(crate) fn retire_unused_git_documents(&mut self, state: &SessionSnapshot) -> Vec<Effect> {
        if self.comparison_documents.is_empty() {
            return Vec::new();
        }
        let mut in_use = BTreeSet::new();
        if let Some(git) = &mut self.git {
            if let Some(editor) = &git.comparison {
                in_use.insert(editor.pane.buffer_id);
            }
            git.changes
                .borrow()
                .retain_comparison_documents(&mut in_use);
            for project in git.projects.values() {
                project.retain_comparison_documents(&mut in_use);
            }
        }
        if let Some(panes) = &self.panes {
            for pane in panes.panes() {
                if self.comparison_documents.contains(&pane.buffer_id)
                    && !self.git_comparison_pane(pane)
                {
                    in_use.insert(pane.buffer_id);
                }
            }
        }
        let replacement = self.comparison_workspace_buffer(state);
        let mut effects = Vec::new();
        for buffer_id in self
            .comparison_documents
            .extract_if(.., |id| !in_use.contains(id))
        {
            self.documents.discard_comparison(buffer_id);
            self.positions.retain(|(id, _), _| *id != buffer_id);
            self.initial_lines.retain(|(id, _), _| *id != buffer_id);
            if let (Some(panes), Some(replacement)) = (&mut self.panes, replacement) {
                panes.replace_buffer(buffer_id, replacement);
            }
            effects.push(Effect::Command(CommandAction::ClosePageDocument {
                buffer_id,
                force: false,
            }));
        }
        effects
    }

    pub(super) fn close_document_comparison(&mut self) {
        let git = self
            .git
            .as_mut()
            .expect("a document comparison owns a Git subscription");
        git.comparison_layer = None;
        git.comparison = None;
        git.previous = None;
        git.query = ComparisonQuery::Idle;
        if git.sidebar_layer.is_none() && git.diff_layer.is_none() && !git.visible {
            self.git.take().unwrap().pages.discard();
        }
    }

    fn sync_document_comparison(&mut self) {
        let Some(id) = self.git.as_ref().and_then(|git| git.comparison_layer) else {
            return;
        };
        let Some(view) = self.stack_layer_view(id).filter(|&view| {
            crate::workbench::stack::mounted_layer(&self.stack.layers[&view])
                .is_some_and(|layer| layer.id == id)
        }) else {
            self.close_document_comparison();
            return;
        };
        let git = self.git.as_mut().unwrap();
        if let Some(editor) = &mut git.comparison {
            editor.move_to_view(view);
        }
        if let ComparisonQuery::Reading(request) | ComparisonQuery::Invalidated(request) =
            &mut git.query
        {
            request.view_id = Some(view);
        }
    }

    pub(super) fn remove_git_project_view(&mut self, view_id: u64) {
        self.sync_document_comparison();
        let Some(git) = &mut self.git else {
            return;
        };
        if git.diff_layer.is_none()
            && git
                .project()
                .is_some_and(|project| project.view_id == view_id)
        {
            git.projects.remove(&git.diff_layer);
            git.project_requested = false;
            git.query = ComparisonQuery::Idle;
        }
        if git
            .comparison
            .as_ref()
            .is_some_and(|editor| editor.pane.view_id == view_id)
        {
            git.comparison = None;
            git.previous = None;
            git.query = ComparisonQuery::Idle;
        }
    }

    pub(super) fn active_git_comparison(&self) -> bool {
        !self.git_sidebar_focused()
            && self.pages.scope().is_none()
            && self
                .active_pane()
                .is_some_and(|pane| self.git_comparison_pane(pane))
    }

    pub(super) fn active_git_project(&self) -> bool {
        self.active_git_comparison()
            && self
                .active_pane()
                .is_some_and(|pane| self.project_diff_pane(pane.view_id))
    }

    pub(super) fn active_git_baseline(&self) -> Option<(&zess_text::TextBuffer, DocumentPane)> {
        if !self.active_git_comparison() {
            return None;
        }
        let comparison = self.git.as_ref()?.active_editor(self.active_pane()?)?;
        Some((comparison.active_baseline()?, comparison.pane))
    }

    pub(super) fn git_worktree_pane(&self) -> Option<DocumentPane> {
        let editor = self.git.as_ref()?.active_editor(self.active_pane()?)?;
        let pane = editor.worktree_pane()?;
        if editor.active_baseline().is_some()
            || editor.awaiting_geometry(&self.documents)
            || editor.cursor_on_fold_marker(&self.documents)
            || self.git_project_selection_mode().is_some()
        {
            return None;
        }
        Some(pane)
    }

    pub(super) fn git_file_reference_path(&self) -> Option<&str> {
        if !self.active_git_comparison() {
            return None;
        }
        let editor = self.git.as_ref()?.active_editor(self.active_pane()?)?;
        let (_, target) = editor.target();
        if editor.active_baseline().is_some() {
            return Some(target.original_path.as_deref().unwrap_or(&target.path));
        }
        Some(&target.path)
    }

    pub(super) fn active_git_baseline_mut(
        &mut self,
    ) -> Option<(&mut zess_text::TextBuffer, DocumentPane)> {
        if !self.active_git_comparison() {
            return None;
        }
        let pane = self.active_pane()?;
        let comparison = self.git.as_mut()?.active_editor_mut(pane)?;
        let pane = comparison.pane;
        Some((comparison.active_baseline_mut()?, pane))
    }

    pub(super) fn git_copy_snapshot(
        &mut self,
    ) -> Option<(TextTarget, u64, &mut zess_text::TextBuffer)> {
        if !self.active_git_comparison() {
            return None;
        }
        let pane = self.active_pane()?;
        let editor = self.git.as_mut()?.active_editor_mut(pane)?;
        let pane = editor.pane;
        let (side, text) = editor.focused_snapshot_mut(&self.documents)?;
        match side {
            SectionSource::Baseline => Some((TextTarget::GitBaseline(pane), BASELINE_VIEW, text)),
            SectionSource::Current => Some((TextTarget::Document(pane), pane.view_id, text)),
        }
    }

    pub(super) fn render_git_comparison(
        &mut self,
        pane: DocumentPane,
        frame: &mut Frame,
        area: PreviewArea,
        focused: bool,
    ) {
        let loading = self
            .statuslines
            .show_document_loading(pane, self.documents.is_waiting_for_document(pane.buffer_id));
        let config = self.editor.catalog().map(|catalog| &catalog.status);
        let loading = if loading {
            loading_text(
                config,
                config.and_then(|config| config.view_options.get("diff")),
            )
        } else {
            ""
        };
        self.git
            .as_mut()
            .unwrap()
            .comparison
            .as_mut()
            .unwrap()
            .render(frame, area, focused, &mut self.documents, loading);
    }

    pub(super) fn git_mouse(
        &mut self,
        event: &MouseEvent,
        scroll_lines: usize,
        state: &SessionSnapshot,
    ) -> Result<Option<PageMouseHit>> {
        if self.fullscreen_pane().is_some() {
            return Ok(None);
        }
        let pressing = matches!(event.kind, MouseKind::Press | MouseKind::DoubleClick);
        if matches!(event.kind, MouseKind::Drag | MouseKind::Release)
            && self.git_project_dragging()
            && self.git_project_mouse(event, scroll_lines)?
        {
            return Ok(Some(PageMouseHit::Handled));
        }
        let height = self.editor.source_height(self.height);
        let hit = self.visible_git().and_then(|git| {
            if git.sidebar_layer.is_some() || git.diff_layer.is_some() {
                self.pane_rectangles(self.width, height)
                    .into_iter()
                    .find(|(_, area)| area.contains(event.column.into(), event.row.into()))
                    .map(|(pane, area)| (Some(pane.view_id), area))
            } else {
                git.area(self.width, height)
                    .filter(|area| area.contains(event.column.into(), event.row.into()))
                    .map(|area| (None, area))
            }
        });
        if pressing
            && let Some((Some(view), _)) = hit
            && (self.git_sidebar_pane(view) || self.project_diff_pane(view))
        {
            self.focus_pane(view);
        }
        if let Some((view, area)) =
            hit.filter(|(view, _)| view.is_none_or(|view| self.git_sidebar_pane(view)))
        {
            return self.git_sidebar_mouse(view, area, event, scroll_lines, state);
        }
        if self.git_project_mouse(event, scroll_lines)? {
            return Ok(Some(PageMouseHit::Handled));
        }
        if let Some(comparison) = self.git.as_mut().and_then(|git| git.comparison.as_mut()) {
            let pane = comparison.pane;
            if self.maximized_pane().is_none_or(|active| active == pane)
                && matches!(self.pane_surface(pane.view_id), PaneSurface::Comparison)
            {
                let comparison = self.git.as_mut().unwrap().comparison.as_mut().unwrap();
                if comparison.mouse(event, scroll_lines, &mut self.documents)?
                    || comparison.index_hit(event)
                {
                    if pressing {
                        self.focus_git_sidebar(false);
                        self.focus_pane(pane.view_id);
                    }
                    return Ok(Some(PageMouseHit::Handled));
                }
            }
        }
        if pressing {
            self.focus_git_sidebar(false);
        }
        Ok(None)
    }

    fn git_sidebar_mouse(
        &mut self,
        view: Option<u64>,
        area: PreviewArea,
        event: &MouseEvent,
        scroll_lines: usize,
        state: &SessionSnapshot,
    ) -> Result<Option<PageMouseHit>> {
        let pressing = matches!(event.kind, MouseKind::Press | MouseKind::DoubleClick);
        let height = u16::try_from(area.height).expect("the sidebar fits the terminal height") + 1;
        if let Some(layer) = view.and_then(|view| self.stack.layers.get_mut(&view)?.last_mut())
            && let zess_protocol::workspace_view::LayerContent::GitSidebar { position, .. } =
                &mut layer.content
            && let Some(git) = &self.git
            && Some(layer.id) != git.sidebar_layer
        {
            if matches!(event.kind, MouseKind::ScrollDown | MouseKind::ScrollUp) {
                git.pages
                    .scroll_git_sidebar(position, height, event.kind, scroll_lines);
            }
            return Ok(Some(PageMouseHit::Handled));
        }
        let event = MouseEvent {
            column: event.column
                - u16::try_from(area.x).expect("the sidebar fits the terminal width"),
            row: event.row - u16::try_from(area.y).expect("the sidebar fits the terminal height"),
            ..*event
        };
        if pressing {
            self.focus_git_sidebar(true);
        }
        let git = self.git.as_mut().unwrap();
        git.pages.resize(
            u16::try_from(area.width).expect("the sidebar fits the terminal width"),
            height,
        );
        let hit = git
            .pages
            .mouse(&event, scroll_lines)
            .or(Some(PageMouseHit::Handled));
        if pressing || event.kind == MouseKind::Drag {
            self.jump_git_project(state)?;
        }
        Ok(hit)
    }

    pub(super) fn git_open_from_sidebar(&mut self, argument: Value) -> Result<()> {
        let side = serde_json::from_value(argument["side"].clone())?;
        let target = serde_json::from_value::<DiffTarget>(argument)?;
        let view_id = self
            .git
            .as_ref()
            .and_then(|git| git.diff_layer)
            .and_then(|id| self.stack_layer_view(id))
            .or_else(|| self.active_pane().map(|pane| pane.view_id));
        if self.git_sidebar_focused() && !self.modal_input_active() {
            self.focus_git_sidebar(false);
        }
        // The old document remains interactive while the sidebar comparison loads.
        if let Some(view) = view_id
            && let Some(pane) = self.active_pane().filter(|pane| pane.view_id == view)
            && self.documents.position(pane.buffer_id, view).is_none()
            && let Some(saved) = self.stack.layers.get(&view).and_then(|layers| {
                layers.iter().rev().find_map(|layer| match &layer.content {
                    zess_protocol::workspace_view::LayerContent::Document {
                        buffer_id,
                        position,
                    } if *buffer_id == pane.buffer_id => position.as_ref(),
                    _ => None,
                })
            })
        {
            self.documents
                .restore_deferred_view(pane.buffer_id, view, saved.clone())?;
        }
        let git = self.git.as_mut().unwrap();
        git.projects.remove(&git.diff_layer);
        git.project_requested = false;
        git.read_comparison(ComparisonRequest {
            view_id,
            side,
            target,
            intent: ComparisonIntent::Open,
        });
        Ok(())
    }

    pub(super) fn invalidate_git_sidebar_comparison(&mut self, paths: Option<&[String]>) {
        if let Some(git) = &mut self.git {
            git.invalidate_comparisons(paths);
            if git.projects.is_empty()
                || git.comparison_layer.is_some()
                || git.query.jump_layer().is_some()
            {
                self.refresh_single_comparison(paths);
            }
        }
        self.invalidate_git_gutter(paths);
    }

    fn refresh_single_comparison(&mut self, paths: Option<&[String]>) {
        let Some(git) = &mut self.git else {
            return;
        };
        let mut invalidated = git
            .comparison
            .as_mut()
            .filter(|editor| paths.is_none_or(|paths| paths.contains(&editor.target().1.path)));
        // A failed refresh leaves the displayed editor in place. Only a new
        // baseline can make its source current again.
        if let Some(editor) = &mut invalidated {
            editor.invalidate_baseline();
        }
        match std::mem::take(&mut git.query) {
            ComparisonQuery::Idle => {}
            ComparisonQuery::Reading(request)
                if paths.is_none_or(|paths| paths.contains(&request.target.path)) =>
            {
                git.query = ComparisonQuery::Invalidated(request);
                return;
            }
            ComparisonQuery::PreparingJump(request, _)
                if paths.is_none_or(|paths| paths.contains(&request.target.path)) =>
            {
                git.read_comparison(request);
                return;
            }
            pending => {
                git.query = pending;
                return;
            }
        }
        let Some(comparison) = invalidated else {
            return;
        };
        if self
            .panes
            .as_ref()
            .is_some_and(|panes| panes.panes().contains(&comparison.pane))
        {
            let (side, target) = comparison.target();
            let request = ComparisonRequest {
                view_id: Some(comparison.pane.view_id),
                side,
                target: target.clone(),
                intent: ComparisonIntent::Refresh,
            };
            git.read_comparison(request);
        }
    }

    pub(super) fn reconnect_git_sidebar(&mut self) {
        let retired = std::mem::take(&mut self.comparison_documents);
        for buffer in &retired {
            self.documents.discard_comparison(*buffer);
        }
        let Some(git) = &mut self.git else {
            return;
        };
        git.pages.reconnect();
        if !git.projects.is_empty() {
            git.changes
                .borrow_mut()
                .discard_comparison_documents(&retired);
            for project in git.projects.values_mut() {
                project.discard_comparison_documents(&retired);
            }
            let reconnect_single =
                git.comparison_layer.is_some() || git.query.jump_layer().is_some();
            if !reconnect_single {
                git.query = ComparisonQuery::Idle;
            }
            git.invalidate_comparisons(None);
            self.read_git_project(ProjectRead::Active);
            if !reconnect_single {
                return;
            }
        }
        let git = self.git.as_mut().unwrap();
        match std::mem::take(&mut git.query) {
            ComparisonQuery::Idle => {
                if let Some(editor) = git
                    .comparison
                    .as_ref()
                    .filter(|editor| retired.contains(&editor.pane.buffer_id))
                {
                    let (side, target) = editor.target();
                    let request = ComparisonRequest {
                        view_id: Some(editor.pane.view_id),
                        side,
                        target: target.clone(),
                        intent: ComparisonIntent::Reconnect,
                    };
                    git.read_comparison(request);
                } else {
                    self.refresh_single_comparison(None);
                }
            }
            ComparisonQuery::PreparingJump(request, _) => git.read_comparison(request),
            ComparisonQuery::Reading(mut request) | ComparisonQuery::Invalidated(mut request) => {
                if git
                    .comparison
                    .as_ref()
                    .is_some_and(|editor| retired.contains(&editor.pane.buffer_id))
                    && matches!(request.intent, ComparisonIntent::Refresh)
                {
                    request.intent = ComparisonIntent::Reconnect;
                }
                git.read_comparison(request);
            }
        }
    }

    fn apply_worktree_baseline_to_views(
        &mut self,
        buffer: u64,
        baseline: &IndexSnapshot,
        lines: Option<&ComparisonLines>,
    ) {
        if let Some(git) = &mut self.git {
            git.changes
                .borrow_mut()
                .update_baseline(buffer, baseline, lines);
            for project in git.projects.values_mut() {
                project.update_baseline(buffer, baseline, lines);
            }
        }
        if let Some(git) = &mut self.git
            && let Some(comparison) = match &mut git.query {
                ComparisonQuery::PreparingJump(_, editor) => Some(editor.as_mut()),
                _ => git.comparison.as_mut(),
            }
            && comparison.pane.buffer_id == buffer
        {
            comparison.set_baseline(baseline.clone());
            if let Some(lines) = lines {
                comparison.share_comparison_lines(lines.clone());
            }
        }
    }

    pub(super) fn publish_git_worktree(
        &mut self,
        workspace: &str,
        buffer: u64,
        path: &str,
        baseline: &IndexSnapshot,
    ) -> ComparisonLines {
        let lines = self.cache_git_worktree(workspace, buffer, path, baseline, None);
        self.apply_worktree_baseline_to_views(buffer, baseline, Some(&lines));
        lines
    }

    pub(super) fn update_git_comparison(
        &mut self,
        buffer: u64,
        baseline: &IndexSnapshot,
        predicted_lines: Option<ComparisonLines>,
        state: &SessionSnapshot,
        invalidate_comparison: bool,
    ) {
        if let Some(git) = &mut self.git {
            for project in git.projects.values_mut() {
                project.confirm_stage(buffer, &self.documents);
            }
        }
        if let Some(path) = super::git_gutter::file_path(state, buffer) {
            if invalidate_comparison && let Some(git) = &mut self.git {
                git.query = match std::mem::take(&mut git.query) {
                    ComparisonQuery::Reading(request)
                        if request.side == DiffSide::Unstaged && request.target.path == *path =>
                    {
                        ComparisonQuery::Invalidated(request)
                    }
                    query => query,
                };
            }
            let lines = self.cache_git_worktree(
                &state.workspace_root,
                buffer,
                &path,
                baseline,
                predicted_lines,
            );
            self.apply_worktree_baseline_to_views(buffer, baseline, Some(&lines));
            if invalidate_comparison && let Some(git) = &mut self.git {
                git.invalidate_comparisons(Some(&[path.into_owned()]));
            }
        } else {
            self.apply_worktree_baseline_to_views(buffer, baseline, predicted_lines.as_ref());
        }
    }

    pub(super) fn poll_optimistic_indexes(&mut self) -> bool {
        let project = self.git.as_ref().and_then(GitWorkspace::project);
        self.documents
            .poll_optimistic_indexes(|buffer, documents, baseline| {
                project.and_then(|project| project.stage_head(buffer, documents, baseline))
            })
    }

    pub(super) fn revalidate_git_document_comparison(
        &mut self,
        buffer: u64,
        state: &SessionSnapshot,
    ) {
        self.poll_git_comparison();
        if let Some(editor) = self.git.as_mut().and_then(|git| git.comparison.as_mut())
            && editor.pane.buffer_id == buffer
        {
            editor.invalidate_baseline();
        }
        if let Some(path) = super::git_gutter::file_path(state, buffer) {
            self.invalidate_git_sidebar_comparison(Some(&[path.into_owned()]));
            self.read_git_gutter();
        }
    }

    pub(super) fn poll_git_comparison(&mut self) -> bool {
        let Some(git) = &mut self.git else {
            return false;
        };
        let mut pane_changed = false;
        let mut project_changed = false;
        for project in git.projects.values_mut().filter(|project| project.visible) {
            let previous = project.active_editor().map(|editor| editor.pane);
            project_changed |= project.poll(&mut self.documents, git.pages.awaiting_git_worktree());
            pane_changed |= previous != project.active_editor().map(|editor| editor.pane);
        }
        let comparison_changed = git
            .comparison
            .as_mut()
            .is_some_and(|editor| editor.poll_comparison(&self.documents));
        if pane_changed || project_changed {
            project_changed |= self.activate_git_project();
        }
        let hunk_changed = self.poll_git_project_hunk_jump();
        let moved = self.poll_project_motion();
        self.read_git_project(ProjectRead::Selection);
        project_changed || comparison_changed || hunk_changed || moved
    }

    fn open_git_comparison(
        &mut self,
        buffer_id: u64,
        comparison: GitComparison,
        request: &ComparisonRequest,
        state: &SessionSnapshot,
    ) {
        if !self.git_diff_visible()
            && self
                .git
                .as_ref()
                .is_none_or(|git| git.comparison_layer.is_none())
        {
            return;
        }
        let comparison_lines = match &comparison {
            GitComparison::Unstaged { target, baseline } => Some(self.publish_git_worktree(
                &state.workspace_root,
                buffer_id,
                &target.path,
                baseline,
            )),
            _ => None,
        };
        let git = self.git.as_mut().unwrap();
        let panes = self.panes.get_or_insert_with(|| {
            DocumentPanes::new(host_view(state).map_or(1, |view| view.view_id), buffer_id)
        });
        let Some(previous) = request
            .view_id
            .map_or_else(|| Some(panes.active()), |view_id| panes.get(view_id))
        else {
            return;
        };
        let pane = DocumentPane {
            buffer_id,
            view_id: previous.view_id,
        };
        let focus = matches!(request.intent, ComparisonIntent::Open);
        if !focus
            && !matches!(request.intent, ComparisonIntent::Reconnect)
            && !git
                .comparison
                .as_ref()
                .is_some_and(|editor| editor.pane == previous)
        {
            return;
        }
        let staged = matches!(comparison, GitComparison::Staged { .. });
        let mut previous_position = None;
        if let Some(editor) = &mut git.comparison {
            if editor.pane.view_id != pane.view_id {
                if editor.target().0 == DiffSide::Staged
                    && let Some(previous) = git.previous
                {
                    panes.set_buffer(previous.view_id, previous.buffer_id);
                }
                git.previous = Some(previous);
            } else if staged && editor.target().0 == DiffSide::Unstaged {
                git.previous = Some(previous);
            } else if !focus
                && staged
                && pane.buffer_id != editor.pane.buffer_id
                && editor.target() == (request.side, &request.target)
            {
                previous_position = DeferredView::for_replacement(&self.documents, editor.pane);
            }
            editor.update_comparison(pane, comparison);
        } else {
            git.previous = Some(previous);
            git.comparison = Some(DiffEditor::comparison(pane, comparison));
        }
        if let Some(lines) = comparison_lines {
            git.comparison
                .as_mut()
                .unwrap()
                .share_comparison_lines(lines);
        }
        panes.set_buffer(pane.view_id, pane.buffer_id);
        self.documents.open(pane.buffer_id);
        if let Some(position) = previous_position {
            self.positions
                .insert((pane.buffer_id, pane.view_id), position);
        }
        if let Some(pages) = self.pages_mut(pane.view_id) {
            pages.set_source_buffer(Some(pane.buffer_id));
        }
    }

    pub(super) fn complete_git_comparison(
        &mut self,
        outcome: GitComparisonOutcome,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<()> {
        self.sync_document_comparison();
        let Some(git) = self.git.as_mut() else {
            return Ok(());
        };
        let request = match std::mem::take(&mut git.query) {
            ComparisonQuery::Idle => return Ok(()),
            pending @ ComparisonQuery::PreparingJump(..) => {
                git.query = pending;
                return Ok(());
            }
            ComparisonQuery::Reading(request) => request,
            ComparisonQuery::Invalidated(request) => {
                git.read_comparison(request);
                return Ok(());
            }
        };
        if let ComparisonIntent::Jump { layer } = request.intent {
            return self.complete_git_jump(request, layer, outcome, state);
        }
        if let ComparisonIntent::Symbol { revision, selected } = request.intent {
            self.receive_git_project_symbol(
                request,
                revision,
                selected,
                outcome,
                effects,
                &state.workspace_root,
            );
            return Ok(());
        }
        if matches!(outcome, GitComparisonOutcome::Unavailable(_))
            && git.comparison_layer.is_some()
            && git.comparison.is_none()
        {
            self.close_document_comparison();
        }
        match outcome {
            GitComparisonOutcome::Document(document) => {
                self.open_git_comparison(document.buffer_id, document.comparison, &request, state);
            }
            GitComparisonOutcome::Unavailable(GitComparisonUnavailable::Binary) => {
                effects.push(Effect::Notice("Binary file".into()));
            }
            GitComparisonOutcome::Unavailable(GitComparisonUnavailable::Failed { error }) => {
                effects.push(Effect::Error(error));
            }
            GitComparisonOutcome::Symbol { .. } => {}
        }
        Ok(())
    }

    pub(super) fn close_git_comparison(&mut self, pane: DocumentPane) -> bool {
        let surface = self.pane_surface(pane.view_id);
        match surface {
            PaneSurface::PendingComparison | PaneSurface::Comparison
                if let Some(layer) = self.git.as_ref().and_then(|git| git.comparison_layer) =>
            {
                self.forget_git_jumps(layer);
                self.close_document_comparison();
                return true;
            }
            PaneSurface::ProjectDiff | PaneSurface::Comparison => {}
            _ => return false,
        }
        let git = self.git.as_mut().unwrap();
        if matches!(surface, PaneSurface::ProjectDiff) {
            let project = git.projects.remove(&git.diff_layer).unwrap();
            git.project_requested = false;
            git.query = ComparisonQuery::Idle;
            if let Some(previous) = project.previous
                && let Some(panes) = &mut self.panes
            {
                panes.set_buffer(pane.view_id, previous.buffer_id);
                if let Some(pages) = self.pages_mut(pane.view_id) {
                    pages.set_source_buffer(Some(previous.buffer_id));
                }
            }
            return true;
        }
        let comparison = git.comparison.take().unwrap();
        if comparison.target().0 == DiffSide::Staged
            && let Some(previous) = git.previous
            && let Some(panes) = &mut self.panes
        {
            panes.set_buffer(pane.view_id, previous.buffer_id);
            self.pages.set_source_buffer(Some(previous.buffer_id));
        }
        git.query = ComparisonQuery::Idle;
        git.previous = None;
        true
    }

    pub(super) fn focus_git_project_editor(&mut self) {
        self.focus_git_sidebar(false);
        if let Some(view_id) = self
            .git
            .as_ref()
            .and_then(GitWorkspace::project)
            .map(|project| project.view_id)
        {
            self.focus_pane(view_id);
        }
    }

    fn git_project_command(&mut self, name: &str, effects: &mut Vec<Effect>) -> Result<bool> {
        let Some(pane) = self.active_pane() else {
            return Ok(false);
        };
        if pane.view_id != self.git.as_ref().unwrap().project().unwrap().view_id {
            return Ok(false);
        }
        if self.git_project_selection_command(name, effects)? {
            return Ok(true);
        }
        let project = self.git.as_mut().unwrap().project_mut().unwrap();
        match name {
            name if let Some(command) = zess_plugin::ProjectDiffFoldCommand::parse(name) => {
                project.fold_command(command, &mut self.documents);
            }
            "move-down" | "move-up" if project.active_unavailable() => {}
            "move-down" | "move-up" => {
                let Some(editor) = project
                    .active_editor_mut()
                    .filter(|editor| editor.pane == pane)
                else {
                    anyhow::bail!("wait for the Git comparison to finish");
                };
                return editor.move_across_folds(&mut self.documents, name == "move-down");
            }
            "escape"
                if project
                    .active_editor()
                    .is_none_or(|editor| self.documents.text(editor.pane.buffer_id).is_none()) => {}
            "page-half-down" | "page-half-up"
                if project.half_page(name == "page-half-down", &mut self.documents) =>
            {
                self.sync_git_project_sidebar();
                self.activate_git_project();
                self.read_git_project(ProjectRead::Active);
            }
            _ if project.active_editor().is_none_or(|editor| {
                editor.pane != pane || self.documents.text(editor.pane.buffer_id).is_none()
            }) && (TextCommand::parse(name).is_some()
                || matches!(name, "write" | "write-quit" | "reload")) =>
            {
                anyhow::bail!("wait for the Git comparison to finish");
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    pub(super) fn git_has_selection(&self, state: &SessionSnapshot) -> bool {
        if let Some(mode) = self.git_project_selection_mode() {
            return mode == "select";
        }
        if self.active_git_comparison()
            && let Some(git) = &self.git
        {
            return self
                .active_pane()
                .and_then(|pane| git.active_editor(pane))
                .is_some_and(|editor| editor.in_select_mode(&self.documents));
        }
        self.active_document(state)
            .and_then(|pane| self.documents.mode(pane.buffer_id, pane.view_id))
            == Some("select")
    }

    pub(super) fn git_selection_side(&self, state: &SessionSnapshot) -> Option<DiffSide> {
        if self.active_git_project() {
            return self
                .git
                .as_ref()?
                .project()?
                .selection_side(&self.documents);
        }
        if self.active_git_comparison()
            && let Some(editor) = self.git.as_ref()?.active_editor(self.active_pane()?)
        {
            if self.pages.git_path_pending(editor.worktree_path()) {
                return None;
            }
            return editor.selection_side(&self.documents);
        }
        let pane = self.active_document(state)?;
        if !self.git_gutter_is_ready(pane, state) {
            return None;
        }
        self.git_gutter_lines(pane, state)?
            .has_selected_changes(pane, &self.documents)
            .then_some(DiffSide::Unstaged)
    }

    pub(super) fn git_cursor_hunk(&self, state: &SessionSnapshot) -> Option<CursorHunk> {
        if self.git_sidebar_focused() {
            return None;
        }
        if self.active_git_project() {
            let project = self.git.as_ref()?.project()?;
            return project.cursor_hunk(&self.documents);
        }
        if self.active_git_comparison()
            && let Some(editor) = self.git.as_ref()?.active_editor(self.active_pane()?)
        {
            if self.pages.git_path_pending(editor.worktree_path()) {
                return None;
            }
            return editor
                .cursor_hunk_side(&self.documents)
                .map(CursorHunk::Exact);
        }
        self.active_document(state)
            .filter(|&pane| self.git_gutter_has_hunk(pane, state))
            .map(|_| CursorHunk::Exact(DiffSide::Unstaged))
    }

    pub(super) fn git_hunk_is_file_deletion(&self) -> bool {
        self.active_git_comparison()
            && self
                .git
                .as_ref()
                .and_then(|git| git.active_editor(self.active_pane()?))
                .is_some_and(DiffEditor::is_worktree_deleted)
    }

    pub(crate) fn next_git_sidebar_file(&self, action: &CommandAction) -> Option<(u64, String)> {
        self.git
            .as_ref()?
            .pages
            .next_git_sidebar_file(action, self.editor.catalog())
    }

    pub(crate) fn advance_git_sidebar(
        &mut self,
        subscription_id: u64,
        id: &str,
        state: &SessionSnapshot,
    ) -> Result<()> {
        if self.git_sidebar_focused() && self.git_sidebar_subscription(subscription_id) {
            let git = self.git.as_mut().unwrap();
            git.pages.select_git_sidebar_item(id);
            if git.pages.primary_item() == Some(id) {
                self.jump_git_project(state)?;
            }
        }
        Ok(())
    }

    pub(super) fn advance_document_stage(
        &mut self,
        buffer_id: u64,
        view_id: Option<u64>,
        state: &SessionSnapshot,
    ) {
        let Some(view_id) = view_id else {
            return;
        };
        let pane = DocumentPane { buffer_id, view_id };
        if self.active_git_project() || self.active_document(state) != Some(pane) {
            return;
        }
        if self.active_git_comparison() {
            self.git
                .as_mut()
                .and_then(|git| git.comparison.as_mut())
                .expect("the active single-file comparison has a loaded editor")
                .advance_stage();
        } else if let Some(lines) = self.git_gutter_lines(pane, state).cloned() {
            lines.advance_worktree_hunk(pane, &mut self.documents);
        }
    }

    pub(super) fn git_native_command(
        &mut self,
        name: &str,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<bool> {
        if let Some(motion) = zess_plugin::HunkMotion::parse(name) {
            if self.git_sidebar_focused() || self.active_git_project() {
                ensure!(
                    self.git_project_selection_mode().is_none(),
                    "press Escape to clear the cross-file selection before jumping to a hunk"
                );
                self.begin_git_project_hunk_jump(motion);
                return Ok(true);
            }
            if self.active_git_comparison() {
                self.jump(|workbench| {
                    let editor = workbench.git.as_mut().unwrap().comparison.as_mut().unwrap();
                    editor.move_hunk(motion, &mut workbench.documents)
                })?;
                return Ok(true);
            }
        }
        if self.active_git_project()
            && let Some(action) = project::HunkAction::parse(name)
        {
            return self.git_project_hunk_command(action, state, effects);
        }
        let text = TextCommand::parse(name);
        if let Some(command) = text
            && command != TextCommand::Escape
            && self.active_git_project()
            && let Some(project) = self.git.as_ref().and_then(GitWorkspace::project)
        {
            project.ensure_motion_ready()?;
        }
        if text.is_some()
            || matches!(
                zess_plugin::ProjectDiffFoldCommand::parse(name),
                Some(
                    zess_plugin::ProjectDiffFoldCommand::Next
                        | zess_plugin::ProjectDiffFoldCommand::Previous
                )
            )
        {
            self.cancel_git_project_hunk_jump();
            if let Some(editor) = self.git.as_mut().and_then(|git| git.comparison.as_mut()) {
                editor.cancel_hunk_navigation();
            }
        }
        if self.git_view_command(name, state, effects)? {
            return Ok(true);
        }
        if self.git_sidebar_focused() {
            return self.git_sidebar_command(name, state, effects);
        }
        if self.active_git_comparison()
            || name == "preview.return"
                && matches!(self.active_surface(), PaneSurface::PendingComparison)
        {
            if name == "preview.return"
                && let Some(id) = self
                    .active_pane()
                    .and_then(|pane| self.stack_top(pane.view_id))
                && self
                    .git
                    .as_ref()
                    .is_some_and(|git| git.diff_layer == Some(id))
            {
                self.capture_stacks();
                return self.remove_layers(&[id], false, state, effects);
            }
            return self.git_comparison_command(name, effects);
        }
        Ok(false)
    }

    fn git_view_command(
        &mut self,
        name: &str,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<bool> {
        match name {
            "git.project-diff.symbols" => {
                self.open_git_project_symbols(state)?;
            }
            "git.project-diff.symbols.open" => {
                self.open_git_project_symbol()?;
            }
            "git.project-diff.symbols.close" if self.pages.has_multi_buffer_outline() => {
                if let Some(pane) = self.active_pane() {
                    self.close_page_layer(pane.view_id, false, state, effects)?;
                }
            }
            "git.sidebar" => self.toggle_git_sidebar(state, effects)?,
            "git.diff" => self.open_git_diff(state)?,
            "git.diff.show-staged" | "git.diff.show-unstaged" => {
                let side = if name == "git.diff.show-staged" {
                    DiffSide::Staged
                } else {
                    DiffSide::Unstaged
                };
                self.toggle_git_project_comparison(side, state)?;
            }
            "git.diff.layout.toggle" => self.change_git_diff_layout(None)?,
            "git.diff.layout.split" => self.change_git_diff_layout(Some(Layout::Split))?,
            "git.diff.layout.unified" => self.change_git_diff_layout(Some(Layout::Unified))?,
            "git.sidebar.open" => {
                self.require_workspace()?;
                if let Some(git) = &mut self.git {
                    if git.pages.git_sidebar_directory_selected() {
                        self.command(
                            zess_plugin::CommandInvocation {
                                name: "git.sidebar.right".into(),
                                argument: None,
                            },
                            state,
                            effects,
                        )?;
                    } else {
                        self.enter_git_project_file(state)?;
                    }
                }
            }
            "git.sidebar.focus-editor" if self.git_sidebar_focused() => {
                self.reveal_git_target(true, state)?;
                self.select_git_project_file(state);
                self.focus_git_project_editor();
            }
            _ => {
                let focused = self.git_focus_command(name);
                if focused {
                    self.cancel_git_project_hunk_jump();
                }
                return Ok(focused);
            }
        }
        Ok(true)
    }

    fn git_focus_command(&mut self, name: &str) -> bool {
        if !self.git_sidebar_focused()
            && matches!(name, "focus-left" | "focus-right")
            && self.pages.focus_preview_side(if name == "focus-left" {
                SectionSource::Baseline
            } else {
                SectionSource::Current
            })
        {
            return true;
        }
        if matches!(name, "focus-left" | "focus-right")
            && self.active_git_comparison()
            && self.git_project_selection_mode().is_none()
            && let Some(pane) = self.active_pane()
            && let Some(editor) = self
                .git
                .as_mut()
                .and_then(|git| git.active_editor_mut(pane))
        {
            let side = if name == "focus-left" {
                SectionSource::Baseline
            } else {
                SectionSource::Current
            };
            if editor.focus_comparison_side(side, &mut self.documents) {
                return true;
            }
        }
        match name {
            "focus-next" | "focus-left" | "focus-right" | "focus-up" | "focus-down"
                if self
                    .git
                    .as_ref()
                    .is_some_and(|git| git.sidebar_layer.is_some())
                    && (self.git_sidebar_focused() || self.active_git_project()) =>
            {
                if self.fullscreen_pane().is_none()
                    && self.active_draft().is_none()
                    && self.prompt.is_none()
                {
                    self.focus_pane_by_command(name);
                }
            }
            "focus-right"
                if self.git_sidebar_focused()
                    && self.git.as_ref().unwrap().sidebar_layer.is_none() =>
            {
                self.focus_git_project_editor();
            }
            "git.sidebar.focus" | "focus-left"
                if self.visible_git().is_some_and(|git| {
                    git.visible && (name == "git.sidebar.focus" || git.sidebar_layer.is_none())
                }) =>
            {
                let at_left_edge = self.active_pane().is_none_or(|pane| {
                    let height = self.editor.source_height(self.height);
                    let area = self.editor_area(self.width, height);
                    self.panes.as_ref().is_none_or(|panes| {
                        panes
                            .rectangles(area)
                            .iter()
                            .any(|(current, rect)| *current == pane && rect.x == area.x)
                    })
                });
                if name == "git.sidebar.focus" || at_left_edge {
                    self.focus_git_sidebar(true);
                } else {
                    return false;
                }
            }
            _ => return false,
        }
        true
    }

    fn toggle_git_sidebar(
        &mut self,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<()> {
        self.require_workspace()?;
        let Some(git) = self.git.as_mut().filter(|git| git.visible) else {
            return self.open_git_sidebar(state);
        };
        if let Some(id) = git.sidebar_layer {
            self.remove_layers(&[id], false, state, effects)?;
            return Ok(());
        }
        git.visible = false;
        if matches!(
            &git.query,
            ComparisonQuery::Reading(request) | ComparisonQuery::Invalidated(request)
                if matches!(request.intent, ComparisonIntent::Open)
        ) {
            git.query = ComparisonQuery::Idle;
        }
        self.focus_git_sidebar(false);
        self.update_git_project(state);
        Ok(())
    }

    pub(crate) fn open_git_sidebar(&mut self, state: &SessionSnapshot) -> Result<()> {
        if let Some(id) = self.git.as_ref().and_then(|git| git.sidebar_layer) {
            self.reveal_stack_layer(id)?;
            self.focus_git_sidebar(true);
            self.reveal_git_target(false, state)?;
        } else if let Some(pane) = self.active_pane() {
            return self.open_stack_git(pane, state);
        } else if let Some(git) = &mut self.git {
            git.visible = true;
            self.focus_git_sidebar(true);
        } else {
            self.git = Some(GitWorkspace::new(self.pages.sibling(), true));
        }
        self.git.as_mut().unwrap().project_requested = true;
        self.update_git_project(state);
        Ok(())
    }

    fn open_git_diff(&mut self, state: &SessionSnapshot) -> Result<()> {
        self.require_workspace()?;
        if self.git.as_ref().is_some_and(|git| git.visible) {
            self.reveal_git_target(true, state)?;
            self.git.as_mut().unwrap().project_requested = true;
            self.update_git_project(state);
            self.focus_git_project_editor();
            return Ok(());
        }
        if self.active_git_comparison() {
            return Ok(());
        }
        let pane = self
            .active_document(state)
            .context("open a workspace file to show its Git comparison")?;
        let path = state
            .buffers
            .iter()
            .find(|buffer| buffer.id == pane.buffer_id)
            .and_then(|buffer| match &buffer.kind {
                BufferKind::Text { path: Some(path) } => {
                    super::presentation::relative_title(path, &state.workspace_root)
                }
                _ => None,
            })
            .context("open a workspace file to show its Git comparison")?;
        self.initialize_stack(pane);
        let layer = self
            .stack_top(pane.view_id)
            .expect("an initialized document pane has a top layer");
        let git = self
            .git
            .get_or_insert_with(|| GitWorkspace::new(self.pages.sibling(), false));
        if git.comparison_layer != Some(layer) {
            git.comparison = None;
            git.previous = None;
        }
        git.comparison_layer = Some(layer);
        git.read_comparison(ComparisonRequest {
            view_id: Some(pane.view_id),
            side: DiffSide::Unstaged,
            target: DiffTarget {
                path: path.to_owned(),
                original_path: None,
            },
            intent: ComparisonIntent::Open,
        });
        Ok(())
    }

    pub(super) fn git_project_visible(&self) -> bool {
        self.git
            .as_ref()
            .and_then(GitWorkspace::project)
            .is_some_and(|project| self.project_diff_pane(project.view_id))
    }

    fn change_git_diff_layout(&mut self, layout: Option<Layout>) -> Result<()> {
        if !self.git_sidebar_focused() && self.pages.change_git_preview_layout(layout) {
            return Ok(());
        }
        if self.git_project_visible() {
            self.git
                .as_mut()
                .unwrap()
                .project_mut()
                .unwrap()
                .change_layout(layout);
            return Ok(());
        }
        if self.active_git_comparison()
            && let Some(comparison) = self.git.as_mut().and_then(|git| git.comparison.as_mut())
        {
            comparison.change_layout(layout);
            return Ok(());
        }
        anyhow::bail!("open a Git comparison to switch its layout");
    }

    fn git_sidebar_command(
        &mut self,
        name: &str,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<bool> {
        if matches!(name, "focus-next" | "quit" | "quit!") {
            if let Some(id) = self.git.as_ref().and_then(|git| git.sidebar_layer) {
                if name == "focus-next" {
                    return Ok(false);
                }
                return self.remove_layers(&[id], name == "quit!", state, effects);
            }
            self.focus_git_sidebar(false);
            return Ok(true);
        }
        if let Some(digit) = page_count_digit(name) {
            self.page_count.push(digit);
            return Ok(true);
        }
        let count = std::mem::take(&mut self.page_count).value().unwrap_or(1);
        if let Some(direction) = crate::pages::preview_scroll_direction(name) {
            self.scroll_git_preview(direction, count);
            return Ok(true);
        }
        let git = self.git.as_mut().unwrap();
        if name == "data.escape"
            && git.pages.escape_closes_page()
            && let Some(id) = git.sidebar_layer
        {
            self.capture_stacks();
            return self.remove_layers(&[id], false, state, effects);
        }
        let previous = git.pages.primary_item().map(str::to_owned);
        let handled = git.pages.command(name, count);
        if handled && git.pages.primary_item() != previous.as_deref() {
            self.jump_git_project(state)?;
        }
        Ok(handled)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "The dispatch keeps each comparison command beside the side, pane, and subscription that determine its local edit or server request."
    )]
    fn git_comparison_command(&mut self, name: &str, effects: &mut Vec<Effect>) -> Result<bool> {
        if name == "preview.return" {
            let pane = self.active_pane().unwrap();
            return Ok(self.close_git_comparison(pane));
        }
        if self.active_git_project() && self.git_project_command(name, effects)? {
            return Ok(true);
        }
        let registers = self.documents.registers();
        let pane = self
            .active_pane()
            .expect("a Git comparison is active in the focused pane");
        let git = self.git.as_mut().unwrap();
        let subscription = git.pages.subscription();
        if name == "preview.open-source" {
            let editor = git
                .active_editor(pane)
                .context("wait for the Git comparison to finish")?;
            let (_, target) = editor.target();
            let source = editor.pane;
            let action = CommandAction::OpenComparisonSource {
                source_buffer_id: source.buffer_id,
                path: target.path.clone(),
                line: editor.source_line(&self.documents)?,
            };
            effects.push(Effect::DocumentJump {
                source: self.jump_source(source),
                action,
            });
            return Ok(true);
        }
        let Some(comparison) = git.active_editor_mut(pane) else {
            return Ok(false);
        };
        if matches!(
            name,
            "diff.apply-selection"
                | "git.diff.stage-hunk"
                | "git.diff.unstage-hunk"
                | "git.diff.restore-hunk"
        ) {
            let (_, target) = comparison.target();
            ensure!(
                !self.pages.git_path_pending(&target.path),
                "wait for Git to finish updating this file"
            );
        }
        let selection = comparison.in_select_mode(&self.documents);
        match name {
            "git.diff.restore-hunk" if selection => {
                let changes = comparison.selected_changes(&self.documents)?;
                project::restore_project_hunk(
                    &changes,
                    comparison,
                    &mut self.documents,
                    subscription,
                    effects,
                )?;
                if !comparison.is_worktree_deleted() {
                    self.keep_edited_document(pane);
                }
            }
            "diff.apply-selection" | "git.diff.stage-hunk" if comparison.is_worktree_deleted() => {
                let (path, index, selection) = comparison
                    .selected_changes(&self.documents)?
                    .deletion(comparison)?;
                let subscription_id = subscription.context("Git sidebar is disconnected")?;
                effects.push(Effect::Command(CommandAction::StageWorktreeDeletion {
                    subscription_id,
                    path: path.into(),
                    index: index.clone(),
                    selection,
                }));
            }
            "diff.apply-selection" | "git.diff.stage-hunk"
                if comparison.target().0 == DiffSide::Unstaged =>
            {
                if selection {
                    comparison
                        .selected_changes(&self.documents)?
                        .stage(comparison, &mut self.documents)?;
                } else {
                    comparison.stage_hunk(&mut self.documents)?;
                }
                comparison.prepare_stage_jump(&self.documents);
            }
            "git.diff.restore-hunk" if comparison.is_worktree_deleted() => {
                let (path, index) = comparison.deleted_file_hunk()?;
                let subscription_id = subscription.context("Git sidebar is disconnected")?;
                effects.push(Effect::Command(CommandAction::RestoreWorktreeDeletion {
                    subscription_id,
                    path: path.into(),
                    index: index.clone(),
                    selection: zess_git::DeletionSelection::File,
                }));
            }
            "git.diff.restore-hunk" => {
                comparison.restore_hunk(&mut self.documents)?;
                self.keep_edited_document(pane);
            }
            "diff.apply-selection" | "git.diff.unstage-hunk" => {
                let change = if selection {
                    comparison.unstage_selection(&self.documents)?
                } else {
                    zess_protocol::resource::ProjectChange::Patch(
                        comparison.staged_hunk_patch(&self.documents)?,
                    )
                };
                let subscription_id = subscription.context("Git sidebar is disconnected")?;
                comparison.cancel_hunk_navigation();
                effects.push(Effect::Command(project::project_change_command(
                    subscription_id,
                    vec![change],
                )));
            }
            "reload" if comparison.active_baseline().is_some() => {
                anyhow::bail!("buffer is read-only");
            }
            _ => {
                let Some(command) = TextCommand::parse(name) else {
                    return Ok(false);
                };
                if comparison.active_baseline().is_none() {
                    return Ok(false);
                }
                let origin = self.begin_motion(command);
                let (text, pane) = self.active_git_baseline_mut().unwrap();
                text.set_registers(registers);
                let effect = text.execute(BASELINE_VIEW, command)?;
                self.finish_text_input(TextTarget::GitBaseline(pane), effect, origin, effects);
            }
        }
        Ok(true)
    }
}
