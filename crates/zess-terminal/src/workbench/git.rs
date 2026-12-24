use zess_git::{DiffSide, DiffTarget, IndexSnapshot};
use zess_protocol::resource::{GitComparison, GitComparisonOutcome, GitComparisonUnavailable};
use zess_protocol::workspace_view::layout::SplitRatio;
use zess_ui::Frame;

use super::{presentation::add_subframe, *};
use crate::pages::live_diff::{
    BASELINE_VIEW, ComparisonLines, Editor as DiffEditor, Layout, SectionSource,
    has_explicit_selection,
};
use crate::statusline::loading_text;

mod project;
mod stack;

use crate::pages::SymbolSelection;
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

#[derive(Clone, Copy)]
enum ComparisonIntent {
    Open,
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
}

pub(super) enum GitProjectDocument {
    OutsideProject,
    Pending,
    Available(DocumentPane),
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

impl Workbench {
    pub(super) fn git_patch_covers_file(&self, action: &CommandAction) -> Option<bool> {
        let CommandAction::ApplyPagePatch {
            subscription_id,
            request,
        } = action
        else {
            return None;
        };
        if self.git_sidebar_subscription(*subscription_id) {
            let git = self.git.as_ref()?;
            if let Some(project) = git.project() {
                return project.covers_staged_hunks(request);
            }
            return git.comparison.as_ref()?.covers_staged_hunks(request);
        }
        self.other_pages
            .values()
            .chain([&self.pages])
            .find(|pages| pages.subscription() == Some(*subscription_id))?
            .preview_patch_covers_file(request)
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
        self.git.as_ref().filter(|_| !self.editing_file_layer())
    }

    pub(super) fn git_sidebar_focused(&self) -> bool {
        self.visible_git()
            .is_some_and(|git| git.visible && git.focused)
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
        let Some(git) = &mut self.git else {
            return;
        };
        let Some(area) = git.area(frame.width, frame.height) else {
            return;
        };
        self.render_git_sidebar(frame, area, 0);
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

    pub(super) fn git_comparison_pane(&self, pane: DocumentPane) -> bool {
        self.visible_git().is_some_and(|git| {
            self.project_diff_pane(pane.view_id)
                || git
                    .comparison
                    .as_ref()
                    .is_some_and(|comparison| comparison.pane == pane)
        })
    }

    pub(super) fn git_project_document(&self, pane: DocumentPane) -> GitProjectDocument {
        let project = self.visible_git().and_then(GitWorkspace::project);
        let Some(project) =
            project.filter(|project| project.view_id == pane.view_id && self.git_diff_visible())
        else {
            return GitProjectDocument::OutsideProject;
        };
        if project.awaiting_replacement() {
            return GitProjectDocument::Pending;
        }
        project
            .active_editor()
            .map(|editor| editor.pane)
            .filter(|pane| self.documents.text(pane.buffer_id).is_some())
            .map_or(GitProjectDocument::Pending, GitProjectDocument::Available)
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
        let unused = self
            .comparison_documents
            .difference(&in_use)
            .copied()
            .collect::<Vec<_>>();
        let replacement = self.comparison_workspace_buffer(state);
        for buffer in &unused {
            self.comparison_documents.remove(buffer);
            self.documents.discard_comparison(*buffer);
            self.positions.retain(|(id, _), _| id != buffer);
            self.initial_lines.retain(|(id, _), _| id != buffer);
            if let (Some(panes), Some(replacement)) = (&mut self.panes, replacement) {
                panes.replace_buffer(*buffer, replacement);
            }
        }
        unused
            .into_iter()
            .map(|buffer_id| {
                Effect::Command(CommandAction::ClosePageDocument {
                    buffer_id,
                    force: false,
                })
            })
            .collect()
    }

    pub(super) fn active_document_comparison(&self) -> bool {
        self.git
            .as_ref()
            .and_then(|git| git.comparison_layer)
            .is_some_and(|id| {
                self.active_pane()
                    .and_then(|pane| self.stack_top(pane.view_id))
                    == Some(id)
            })
    }

    fn close_document_comparison(&mut self) {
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
        let Some(view) = self
            .stack_layer_view(id)
            .filter(|&view| self.stack_top(view) == Some(id))
        else {
            self.close_document_comparison();
            return;
        };
        let git = self.git.as_mut().unwrap();
        if let Some(editor) = &mut git.comparison {
            editor.pane.view_id = view;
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

    pub(super) fn git_file_reference_path(&self) -> Option<&str> {
        if !self.active_git_comparison() {
            return None;
        }
        let editor = self.git.as_ref()?.active_editor(self.active_pane()?)?;
        let (_, target) = editor.target()?;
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

    pub(super) fn render_git_comparison(
        &mut self,
        pane: DocumentPane,
        frame: &mut Frame,
        area: PreviewArea,
        focused: bool,
        state: &SessionSnapshot,
    ) -> bool {
        if !self.git_comparison_pane(pane) {
            return false;
        }
        if self.project_diff_pane(pane.view_id) {
            self.render_git_project(pane.view_id, frame, area, focused, state);
            return true;
        }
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
        true
    }

    pub(super) fn git_mouse(
        &mut self,
        event: &MouseEvent,
        scroll_lines: usize,
        state: &SessionSnapshot,
    ) -> Result<Option<PageMouseHit>> {
        if self.editing_file_layer() {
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
            let visible = if self.active_pane() == Some(pane) {
                self.pages.scope().is_none()
            } else {
                self.other_pages
                    .get(&pane.view_id)
                    .is_none_or(|pages| pages.scope().is_none())
                    && self
                        .panes
                        .as_ref()
                        .is_some_and(|panes| panes.panes().contains(&pane))
            };
            if visible {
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
            if git.projects.is_empty() || git.comparison_layer.is_some() {
                self.refresh_single_comparison(paths);
            }
        }
        self.invalidate_git_gutter(paths);
    }

    fn refresh_single_comparison(&mut self, paths: Option<&[String]>) {
        let Some(git) = &mut self.git else {
            return;
        };
        match std::mem::take(&mut git.query) {
            ComparisonQuery::Idle => {}
            ComparisonQuery::Reading(request)
                if paths.is_none_or(|paths| paths.contains(&request.target.path)) =>
            {
                git.query = ComparisonQuery::Invalidated(request);
                return;
            }
            pending => {
                git.query = pending;
                return;
            }
        }
        let Some(comparison) = &git.comparison else {
            return;
        };
        let (side, target) = comparison.target().unwrap();
        if paths.is_some_and(|paths| !paths.contains(&target.path)) {
            return;
        }
        if self
            .panes
            .as_ref()
            .is_some_and(|panes| panes.panes().contains(&comparison.pane))
        {
            git.read_comparison(ComparisonRequest {
                view_id: Some(comparison.pane.view_id),
                side,
                target: target.clone(),
                intent: ComparisonIntent::Refresh,
            });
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
            let reconnect_single = git.comparison_layer.is_some();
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
                    let (side, target) = editor.target().unwrap();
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
        for pages in self.other_pages.values_mut().chain([&mut self.pages]) {
            pages.update_live_diff(buffer, Some(baseline), lines);
        }
        if let Some(git) = &mut self.git {
            git.changes
                .borrow_mut()
                .update_baseline(buffer, baseline, lines);
            for project in git.projects.values_mut() {
                project.update_baseline(buffer, baseline, lines);
            }
        }
        if let Some(comparison) = self.git.as_mut().and_then(|git| git.comparison.as_mut())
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
        for pages in self.other_pages.values_mut().chain([&mut self.pages]) {
            pages.poll_live_diff(&self.documents);
            pages.update_live_diff(buffer, None, None);
        }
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
        if pane_changed {
            self.activate_git_project();
        }
        let hunk_changed = self.poll_git_project_hunk_jump();
        self.read_git_project(ProjectRead::Selection);
        project_changed || comparison_changed || hunk_changed
    }

    fn open_git_comparison(
        &mut self,
        buffer_id: u64,
        comparison: GitComparison,
        request: &ComparisonRequest,
        state: &SessionSnapshot,
    ) {
        if self.editing_file_layer()
            || (!self.git_diff_visible()
                && self
                    .git
                    .as_ref()
                    .is_none_or(|git| git.comparison_layer.is_none()))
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
        let Some(previous) = request.view_id.map_or_else(
            || Some(panes.active()),
            |view_id| {
                panes
                    .panes()
                    .into_iter()
                    .find(|pane| pane.view_id == view_id)
            },
        ) else {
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
                if editor
                    .target()
                    .is_some_and(|(side, _)| side == DiffSide::Staged)
                    && let Some(previous) = git.previous
                {
                    panes.set_buffer(previous.view_id, previous.buffer_id);
                }
                git.previous = Some(previous);
            } else if staged
                && editor
                    .target()
                    .is_some_and(|(side, _)| side == DiffSide::Unstaged)
            {
                git.previous = Some(previous);
            } else if !focus
                && staged
                && pane.buffer_id != editor.pane.buffer_id
                && editor.target() == Some((request.side, &request.target))
            {
                previous_position = self
                    .documents
                    .view_state(editor.pane.buffer_id, editor.pane.view_id);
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
    ) {
        self.sync_document_comparison();
        let Some(git) = self.git.as_mut() else {
            return;
        };
        let request = match std::mem::take(&mut git.query) {
            ComparisonQuery::Idle => return,
            ComparisonQuery::Reading(request) => request,
            ComparisonQuery::Invalidated(request) => {
                git.read_comparison(request);
                return;
            }
        };
        if let ComparisonIntent::Symbol { revision, selected } = request.intent {
            self.receive_git_project_symbol(
                request,
                revision,
                selected,
                outcome,
                effects,
                &state.workspace_root,
            );
            return;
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
    }

    pub(super) fn close_git_comparison(&mut self, pane: DocumentPane) -> bool {
        if let Some(id) = self.git.as_ref().and_then(|git| git.comparison_layer)
            && self.stack_top(pane.view_id) == Some(id)
        {
            self.close_document_comparison();
            return true;
        }
        if !self.git_comparison_pane(pane) {
            return false;
        }
        let git = self.git.as_mut().unwrap();
        if git
            .project()
            .is_some_and(|project| project.view_id == pane.view_id)
        {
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
        if comparison
            .target()
            .is_some_and(|(side, _)| side == DiffSide::Staged)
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

    fn focus_git_project_editor(&mut self) {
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
            "move-left" | "move-right"
                if project.move_across_line_break(name == "move-right", &mut self.documents) => {}
            "move-down" | "move-up"
                if project.move_across_sections(name == "move-down", &mut self.documents) =>
            {
                self.sync_git_project_sidebar();
                self.activate_git_project();
                self.read_git_project(ProjectRead::Active);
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
            "diff.apply-selection"
            | "git.diff.stage-hunk"
            | "git.diff.unstage-hunk"
            | "git.diff.restore-hunk"
                if !project.active_fresh() =>
            {
                anyhow::bail!("wait for the Git comparison to finish");
            }
            _ if project.active_editor().is_none_or(|editor| {
                editor.pane != pane || self.documents.text(editor.pane.buffer_id).is_none()
            }) && (TextCommand::parse(name).is_some()
                || matches!(
                    name,
                    "write"
                        | "write-quit"
                        | "reload"
                        | "diff.apply-selection"
                        | "git.diff.stage-hunk"
                        | "git.diff.unstage-hunk"
                        | "git.diff.restore-hunk"
                )) =>
            {
                anyhow::bail!("wait for the Git comparison to finish");
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    pub(super) fn git_has_selection(&self, state: &SessionSnapshot) -> bool {
        if self.active_git_comparison()
            && let Some(git) = &self.git
        {
            return self.active_git_project()
                && git.project().is_some_and(ProjectDiff::has_text_selection)
                || git
                    .active_editor(self.active_pane().unwrap())
                    .is_some_and(|editor| editor.has_selection(&self.documents));
        }
        if let Some(editor) = self.pages.live_editor() {
            return editor.has_selection(&self.documents);
        }
        self.active_document(state).is_some_and(|pane| {
            self.documents
                .text(pane.buffer_id)
                .is_some_and(|text| has_explicit_selection(text, pane.view_id))
        })
    }

    pub(super) fn git_selection_side(&self, state: &SessionSnapshot) -> Option<DiffSide> {
        if self.active_git_project() {
            return self
                .git
                .as_ref()?
                .project()?
                .selection_side(&self.documents);
        }
        let editor = if self.active_git_comparison() {
            self.git.as_ref()?.active_editor(self.active_pane()?)
        } else {
            self.pages.live_editor()
        };
        if let Some(editor) = editor {
            if self.pages.git_path_pending(editor.worktree_path()) {
                return None;
            }
            return editor.selection_side(&self.documents);
        }
        let pane = self.active_document(state)?;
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
        let editor = if self.active_git_comparison() {
            self.git.as_ref()?.active_editor(self.active_pane()?)
        } else {
            self.pages.live_editor()
        };
        if let Some(editor) = editor {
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

    fn advance_git_comparison(&mut self, side: DiffSide) {
        if !self.active_git_project()
            && let Some(editor) = self.git.as_mut().and_then(|git| git.comparison.as_mut())
        {
            editor.advance_patch(&mut self.documents, side);
        }
    }

    pub(crate) fn advance_git_patch(&mut self, subscription_id: u64, side: DiffSide) {
        if self.active_git_comparison() && self.git_sidebar_subscription(subscription_id) {
            self.advance_git_comparison(side);
        } else if !self.git_sidebar_focused() && self.pages.subscription() == Some(subscription_id)
        {
            self.pages.advance_patch_selection(side);
        }
    }

    pub(super) fn advance_document_stage(
        &mut self,
        buffer_id: u64,
        view_id: Option<u64>,
        state: &SessionSnapshot,
    ) {
        let Some(view_id) = view_id else {
            self.finish_git_project_patch(PatchSource::Document(buffer_id), false);
            return;
        };
        let pane = DocumentPane { buffer_id, view_id };
        if self.active_git_project() {
            self.finish_git_project_patch(PatchSource::Document(pane.buffer_id), true);
            return;
        }
        if self.active_document(state) != Some(pane) {
            return;
        }
        if self.active_git_comparison() {
            self.advance_git_comparison(DiffSide::Unstaged);
        } else if self.pages.live_document() == Some(pane) {
            self.pages.advance_live_diff(&mut self.documents);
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
        if let Some(motion) = zess_plugin::HunkMotion::parse(name)
            && (self.git_sidebar_focused() || self.active_git_project())
        {
            ensure!(
                self.git_project_selection_mode().is_none(),
                "press Escape to clear the cross-file selection before jumping to a hunk"
            );
            self.begin_git_project_hunk_jump(motion);
            return Ok(true);
        }
        let requested = match name {
            "git.diff.stage-hunk" => Some(DiffSide::Unstaged),
            "git.diff.unstage-hunk" => Some(DiffSide::Staged),
            _ => None,
        };
        let mut name = name;
        if let Some(side) = requested
            && self.active_git_project()
        {
            let git = self.git.as_ref().unwrap();
            let project = git.project().unwrap();
            let editor = project
                .active_editor()
                .filter(|editor| {
                    project.active_fresh() && editor.section_layout_ready(&self.documents)
                })
                .context("wait for the Git comparison to finish")?;
            ensure!(
                !git.pages.git_path_pending(editor.worktree_path()),
                "wait for Git to finish updating this file"
            );
            if self.git_has_selection(state) {
                ensure!(
                    self.git_selection_side(state) == Some(side),
                    "select changes from the requested Git comparison"
                );
                name = "diff.apply-selection";
            } else {
                match project.cursor_hunk(&self.documents) {
                    Some(CursorHunk::Exact(current)) if current == side => {}
                    Some(CursorHunk::Overlap) => anyhow::bail!(
                        "open the staged or working comparison to apply overlapping changes"
                    ),
                    _ => {
                        self.begin_git_project_hunk_jump(zess_plugin::HunkMotion::Next);
                        return Ok(true);
                    }
                }
            }
        }
        if TextCommand::parse(name).is_some()
            || matches!(
                zess_plugin::ProjectDiffFoldCommand::parse(name),
                Some(
                    zess_plugin::ProjectDiffFoldCommand::Next
                        | zess_plugin::ProjectDiffFoldCommand::Previous
                )
            )
        {
            self.cancel_git_project_hunk_jump();
        }
        if self.git_view_command(name, state, effects)? {
            return Ok(true);
        }
        if self.git_sidebar_focused() {
            return self.git_sidebar_command(name, state, effects);
        }
        if self.active_git_comparison()
            || self.active_document_comparison()
                && matches!(name, "quit" | "quit!" | "preview.return")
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
                        self.reveal_git_target(true, state)?;
                        self.select_git_project_file(state);
                        self.focus_git_project_editor();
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
                if self.page_document.is_none() && self.draft.is_none() && self.prompt.is_none() {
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
                    let left = self.editor_area(self.width, height).x;
                    self.pane_rectangles(self.width, height)
                        .iter()
                        .any(|(current, area)| *current == pane && area.x == left)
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
        if let Some(id) = self.git.as_ref().and_then(|git| git.sidebar_layer) {
            if self
                .stack_layer_view(id)
                .is_some_and(|view| self.stack_top(view) == Some(id))
            {
                self.remove_layers(&[id], false, state, effects)?;
            } else {
                self.reveal_stack_layer(id, None)?;
                self.focus_git_sidebar(true);
                self.reveal_git_target(false, state)?;
            }
            return Ok(());
        }
        if let Some(pane) = self.active_pane()
            && !self.git.as_ref().is_some_and(|git| git.visible)
        {
            return self.open_stack_git(pane, state);
        }
        if let Some(git) = &mut self.git {
            git.visible = !git.visible;
            let visible = git.visible;
            if !visible
                && matches!(
                    &git.query,
                    ComparisonQuery::Reading(request)
                        | ComparisonQuery::Invalidated(request)
                        if matches!(request.intent, ComparisonIntent::Open)
                )
            {
                git.query = ComparisonQuery::Idle;
            }
            if visible {
                git.project_requested = true;
            }
            self.focus_git_sidebar(visible);
        } else {
            self.git = Some(GitWorkspace::new(self.pages.sibling(), true));
        }
        self.update_git_project(state);
        Ok(())
    }

    fn open_git_diff(&mut self, state: &SessionSnapshot) -> Result<()> {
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
        if !self.git_diff_visible() {
            return false;
        }
        let Some(view_id) = self
            .visible_git()
            .and_then(GitWorkspace::project)
            .map(|p| p.view_id)
        else {
            return false;
        };
        let pages = if self
            .active_pane()
            .is_some_and(|pane| pane.view_id == view_id)
        {
            Some(&self.pages)
        } else {
            self.other_pages.get(&view_id)
        };
        self.panes
            .as_ref()
            .is_some_and(|panes| panes.panes().iter().any(|pane| pane.view_id == view_id))
            && pages.is_none_or(|pages| pages.scope().is_none())
    }

    fn change_git_diff_layout(&mut self, layout: Option<Layout>) -> Result<()> {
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
        if matches!(name, "quit" | "quit!" | "preview.return") {
            let pane = self.active_pane().unwrap();
            return Ok(self.close_git_comparison(pane));
        }
        if self.active_git_project() && self.git_project_command(name, effects)? {
            return Ok(true);
        }
        if matches!(
            name,
            "diff.apply-selection"
                | "git.diff.stage-hunk"
                | "git.diff.unstage-hunk"
                | "git.diff.restore-hunk"
        ) && self.git_project_hunk_command(name, effects)?
        {
            self.prepare_git_project_patch_jump(name);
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
            let (_, target) = editor
                .target()
                .context("Git comparison has no source file")?;
            effects.push(Effect::OpenComparisonSource {
                source: editor.pane,
                path: target.path.clone(),
                line: editor.source_line(&self.documents)?,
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
        ) && let Some((_, target)) = comparison.target()
        {
            ensure!(
                !self.pages.git_path_pending(&target.path),
                "wait for Git to finish updating this file"
            );
        }
        match name {
            "diff.apply-selection" | "git.diff.stage-hunk" if comparison.is_worktree_deleted() => {
                let (path, index) = if name == "git.diff.stage-hunk" {
                    comparison.deleted_file_hunk()?
                } else {
                    comparison.stage_worktree_deletion()?
                };
                let subscription_id = subscription.context("Git sidebar is disconnected")?;
                effects.push(Effect::Command(CommandAction::StageWorktreeDeletion {
                    subscription_id,
                    path: path.into(),
                    index: index.clone(),
                }));
            }
            "diff.apply-selection"
                if !matches!(comparison.target(), Some((DiffSide::Staged, _))) =>
            {
                comparison.stage(&mut self.documents)?;
            }
            "git.diff.stage-hunk" => comparison.stage_hunk(&mut self.documents)?,
            "git.diff.restore-hunk" if comparison.is_worktree_deleted() => {
                let (path, index) = comparison.deleted_file_hunk()?;
                let subscription_id = subscription.context("Git sidebar is disconnected")?;
                effects.push(Effect::Command(CommandAction::RestoreWorktreeDeletion {
                    subscription_id,
                    path: path.into(),
                    index: index.clone(),
                }));
            }
            "git.diff.restore-hunk" => comparison.restore_hunk(&mut self.documents)?,
            "diff.apply-selection" | "git.diff.unstage-hunk" => {
                let request = if name == "git.diff.unstage-hunk" {
                    comparison.staged_hunk_patch(&self.documents)?
                } else {
                    comparison.staged_patch(&self.documents)?
                };
                let subscription_id = subscription.context("Git sidebar is disconnected")?;
                effects.push(Effect::Command(CommandAction::ApplyPagePatch {
                    subscription_id,
                    request,
                }));
            }
            name if let Some(motion) = zess_plugin::HunkMotion::parse(name) => {
                comparison.move_hunk(motion, &mut self.documents)?;
            }
            "write" | "write-quit" | "reload" if comparison.active_baseline().is_some() => {
                anyhow::bail!("buffer is read-only");
            }
            _ => {
                let Some(text) = comparison.active_baseline_mut() else {
                    return Ok(false);
                };
                let Some(command) = TextCommand::parse(name) else {
                    return Ok(false);
                };
                text.set_registers(registers);
                let effect = text.execute(BASELINE_VIEW, command)?;
                let target = TextTarget::GitBaseline(comparison.pane);
                self.text_effect(target, effect, effects);
            }
        }
        self.prepare_git_project_patch_jump(name);
        Ok(true)
    }
}
