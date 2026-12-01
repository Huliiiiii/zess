use zess_git::{DiffSide, DiffTarget, IndexSnapshot};
use zess_protocol::resource::GitComparison;
use zess_ui::Frame;

use super::{presentation::add_rows, *};
use crate::pages::live_diff::Editor as DiffEditor;
use crate::statusline::loading_text;

enum ComparisonIntent {
    Open,
    Refresh,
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

pub(super) struct Sidebar {
    pub(super) pages: Pages,
    visible: bool,
    focused: bool,
    query: ComparisonQuery,
    comparison: Option<DiffEditor>,
    previous: Option<DocumentPane>,
}

impl Sidebar {
    fn new(mut pages: Pages) -> Self {
        pages.set_source_buffer(None);
        pages.open("git-sidebar", json!({}));
        Self {
            pages,
            visible: true,
            focused: true,
            query: ComparisonQuery::Idle,
            comparison: None,
            previous: None,
        }
    }

    fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
        self.pages.set_focused(focused);
    }

    fn area(&self, width: u16, height: u16) -> Option<PreviewArea> {
        if !self.visible || width < 3 {
            return None;
        }
        Some(PreviewArea {
            width: (usize::from(width) / 3).min(34),
            ..document_area(width, height)
        })
    }

    fn read_comparison(&mut self, request: ComparisonRequest) {
        self.pages
            .open_git_comparison(request.side, request.target.clone());
        self.query = ComparisonQuery::Reading(request);
    }
}

impl Workbench {
    pub(super) fn git_sidebar_focused(&self) -> bool {
        self.git
            .as_ref()
            .is_some_and(|git| git.visible && git.focused)
    }

    pub(super) fn focus_git_sidebar(&mut self, focused: bool) {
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

    pub(super) fn editor_area(&self, width: u16, height: u16) -> PreviewArea {
        let area = document_area(width, height);
        let Some(sidebar) = self.git.as_ref().and_then(|git| git.area(width, height)) else {
            return area;
        };
        let x = sidebar.width + 1;
        PreviewArea {
            x,
            width: area.width - x,
            ..area
        }
    }

    pub(super) fn render_git_sidebar(&mut self, frame: &mut Frame) {
        let Some(git) = &mut self.git else {
            return;
        };
        let Some(area) = git.area(frame.width, frame.height) else {
            return;
        };
        let mut part = Frame {
            width: u16::try_from(area.width).expect("the Git sidebar fits the terminal width"),
            height: frame.height,
            styles: std::mem::take(&mut frame.styles),
            ..Frame::default()
        };
        git.pages.resize(part.width, part.height);
        git.pages.render(
            &mut part,
            self.editor.catalog().map(|catalog| &catalog.status),
            &mut self.statuslines,
            git.focused,
        );
        frame.styles = part.styles;
        if git.focused {
            frame.cursor = part.cursor;
            frame.cursor_shape = part.cursor_shape;
            frame.prompt = part.prompt;
        }
        add_rows(frame, area, part.rows);
    }

    pub(super) fn git_comparison_pane(&self, pane: DocumentPane) -> bool {
        self.git
            .as_ref()
            .and_then(|git| git.comparison.as_ref())
            .is_some_and(|comparison| comparison.pane == pane)
    }

    pub(super) fn active_git_comparison(&self) -> bool {
        !self.git_sidebar_focused()
            && self.pages.scope().is_none()
            && self
                .active_pane()
                .is_some_and(|pane| self.git_comparison_pane(pane))
    }

    pub(super) fn render_git_comparison(
        &mut self,
        pane: DocumentPane,
        frame: &mut Frame,
        area: PreviewArea,
        focused: bool,
    ) -> bool {
        if !self.git_comparison_pane(pane) {
            return false;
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
    ) -> Result<Option<PageMouseHit>> {
        let pressing = matches!(event.kind, MouseKind::Press | MouseKind::DoubleClick);
        let sidebar_area = self
            .git
            .as_ref()
            .and_then(|git| git.area(self.width, self.editor.source_height(self.height)));
        if sidebar_area.is_some_and(|area| area.contains(event.column.into(), event.row.into())) {
            if pressing {
                self.focus_git_sidebar(true);
            }
            let git = self.git.as_mut().unwrap();
            return Ok(git
                .pages
                .mouse(event, scroll_lines)
                .or(Some(PageMouseHit::Handled)));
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

    pub(super) fn git_open_from_sidebar(&mut self, argument: Value) -> Result<()> {
        let side = serde_json::from_value(argument["side"].clone())?;
        let target = serde_json::from_value::<DiffTarget>(argument)?;
        let view_id = self.active_pane().map(|pane| pane.view_id);
        let git = self.git.as_mut().unwrap();
        git.read_comparison(ComparisonRequest {
            view_id,
            side,
            target,
            intent: ComparisonIntent::Open,
        });
        Ok(())
    }

    pub(super) fn refresh_git_comparison(&mut self) {
        let Some(git) = &mut self.git else {
            return;
        };
        match std::mem::take(&mut git.query) {
            ComparisonQuery::Idle => {}
            ComparisonQuery::Reading(request) | ComparisonQuery::Invalidated(request) => {
                git.query = ComparisonQuery::Invalidated(request);
                return;
            }
        }
        let Some(comparison) = &git.comparison else {
            return;
        };
        let (side, target) = comparison.target().unwrap();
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
        let Some(git) = &mut self.git else {
            return;
        };
        git.pages.reconnect();
        match std::mem::take(&mut git.query) {
            ComparisonQuery::Idle => self.refresh_git_comparison(),
            ComparisonQuery::Reading(request) | ComparisonQuery::Invalidated(request) => {
                git.read_comparison(request);
            }
        }
    }

    pub(super) fn update_git_comparison(&mut self, buffer: u64, baseline: IndexSnapshot) {
        self.update_git_gutter(buffer, &baseline);
        if let Some(comparison) = self.git.as_mut().and_then(|git| git.comparison.as_mut())
            && comparison.pane.buffer_id == buffer
        {
            comparison.set_baseline(baseline);
        }
    }

    pub(super) fn poll_git_comparison(&mut self) -> bool {
        self.git
            .as_mut()
            .and_then(|git| git.comparison.as_mut())
            .is_some_and(|comparison| comparison.poll_comparison(&self.documents))
    }

    fn open_git_comparison(
        &mut self,
        buffer_id: u64,
        comparison: GitComparison,
        request: ComparisonRequest,
        state: &SessionSnapshot,
    ) {
        let git = self.git.as_mut().unwrap();
        let panes = self.panes.get_or_insert_with(|| {
            DocumentPanes::new(host_view(state).map_or(1, |view| view.view_id), buffer_id)
        });
        let Some(previous) = (match request.view_id {
            Some(view_id) => panes
                .panes()
                .into_iter()
                .find(|pane| pane.view_id == view_id),
            None => Some(panes.active()),
        }) else {
            return;
        };
        let pane = DocumentPane {
            buffer_id,
            view_id: previous.view_id,
        };
        let focus = matches!(request.intent, ComparisonIntent::Open);
        if !focus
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
            } else if !focus && staged && pane.buffer_id != previous.buffer_id {
                previous_position = self
                    .documents
                    .position(previous.buffer_id, previous.view_id);
            }
            editor.update_comparison(pane, comparison);
        } else {
            git.previous = Some(previous);
            git.comparison = Some(DiffEditor::comparison(pane, comparison));
        }
        panes.set_buffer(pane.view_id, pane.buffer_id);
        self.documents.open(pane.buffer_id);
        if let Some((row, _)) = previous_position {
            self.initial_lines
                .insert((pane.buffer_id, pane.view_id), row);
        }
        if focus && self.git_sidebar_focused() && !self.modal_input_active() {
            self.focus_pane(pane.view_id);
            self.pages.return_to_document();
            self.focus_git_sidebar(false);
        }
        if let Some(pages) = self.pages_mut(pane.view_id) {
            pages.set_source_buffer(Some(pane.buffer_id));
        }
    }

    pub(super) fn complete_git_comparison(
        &mut self,
        document: Option<PageDocument>,
        state: &SessionSnapshot,
    ) -> bool {
        let git = self.git.as_mut().unwrap();
        let request = match std::mem::take(&mut git.query) {
            ComparisonQuery::Idle => return false,
            ComparisonQuery::Reading(request) => request,
            ComparisonQuery::Invalidated(request) => {
                git.read_comparison(request);
                return false;
            }
        };
        if let Some(document) = document
            && let Some(comparison) = document.git_comparison
        {
            self.open_git_comparison(document.buffer_id, comparison, request, state);
        }
        true
    }

    pub(super) fn close_git_comparison(&mut self, pane: DocumentPane) -> bool {
        if !self.git_comparison_pane(pane) {
            return false;
        }
        let git = self.git.as_mut().unwrap();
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

    pub(super) fn git_native_command(
        &mut self,
        name: &str,
        effects: &mut Vec<Effect>,
    ) -> Result<bool> {
        match name {
            "git.sidebar" => {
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
                    self.focus_git_sidebar(visible);
                } else {
                    self.git = Some(Sidebar::new(self.pages.sibling()));
                }
                return Ok(true);
            }
            "git-sidebar.focus-editor" => {
                self.focus_git_sidebar(false);
                return Ok(true);
            }
            "git-sidebar.history" => {
                self.focus_git_sidebar(false);
                self.pages.open("git-history", json!({}));
                return Ok(true);
            }
            "git.sidebar-focus" | "focus-left"
                if self.git.as_ref().is_some_and(|git| git.visible) =>
            {
                let at_left_edge = self.active_pane().is_none_or(|pane| {
                    let height = self.editor.source_height(self.height);
                    let left = self.editor_area(self.width, height).x;
                    self.pane_rectangles(self.width, height)
                        .iter()
                        .any(|(current, area)| *current == pane && area.x == left)
                });
                if name == "git.sidebar-focus" || at_left_edge {
                    self.focus_git_sidebar(true);
                    return Ok(true);
                }
            }
            _ => {}
        }
        if self.git_sidebar_focused() {
            if matches!(name, "focus-next" | "focus-right" | "quit" | "quit!") {
                self.focus_git_sidebar(false);
                return Ok(true);
            }
            if let Some(digit) = page_count_digit(name) {
                self.page_count.push(digit);
                return Ok(true);
            }
            let count = std::mem::take(&mut self.page_count).value().unwrap_or(1);
            return Ok(self.git.as_mut().unwrap().pages.command(name, count));
        }
        if !self.active_git_comparison() {
            return Ok(false);
        }
        let git = self.git.as_mut().unwrap();
        let comparison = git.comparison.as_mut().unwrap();
        match name {
            "diff.apply-selection" => comparison.stage(&mut self.documents)?,
            "git-diff.unstage-hunk" => {
                let request = comparison.staged_patch(&self.documents)?;
                let subscription_id = git
                    .pages
                    .subscription()
                    .context("Git sidebar is disconnected")?;
                effects.push(Effect::Command(CommandAction::ApplyPagePatch {
                    subscription_id,
                    request,
                }));
            }
            "diff.hunk-next" | "diff.hunk-previous" => {
                comparison.move_hunk(name == "diff.hunk-next", &mut self.documents)?;
            }
            "git-diff.toggle-layout" => comparison.toggle_layout(),
            "diff.toggle-text" | "preview.return" => {
                let pane = comparison.pane;
                self.close_git_comparison(pane);
            }
            "preview.open-source" => {
                let pane = comparison.pane;
                if let Some((DiffSide::Staged, target)) = comparison.target() {
                    effects.push(Effect::OpenDocument {
                        view_id: pane.view_id,
                        path: Some(target.path.clone()),
                    });
                }
                self.close_git_comparison(pane);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}
