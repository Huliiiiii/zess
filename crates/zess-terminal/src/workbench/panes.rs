use zess_ui::MouseKind;

use super::*;

#[cfg(test)]
mod tests;

impl Workbench {
    pub(super) fn set_page_focus(&mut self, previous: u64) {
        let active = self.active_pane().unwrap();
        if previous != active.view_id {
            let next = self
                .other_pages
                .remove(&active.view_id)
                .unwrap_or_else(|| self.pages.sibling());
            let mut previous_pages = std::mem::replace(&mut self.pages, next);
            previous_pages.set_focused(false);
            self.other_pages.insert(previous, previous_pages);
            self.pages.set_focused(true);
            self.pages.set_source_buffer(Some(active.buffer_id));
            self.page_count.clear();
            self.clipboard = None;
            self.sync_git_stack();
        }
    }

    pub(super) fn focus_pane(&mut self, view_id: u64) {
        let Some(panes) = &mut self.panes else {
            return;
        };
        let previous = panes.active().view_id;
        if panes.focus(view_id) {
            self.set_page_focus(previous);
        }
    }

    pub(super) fn toggle_pane_zoom(&mut self) {
        self.pane_zoomed = !self.pane_zoomed
            && self
                .panes
                .as_ref()
                .is_some_and(|panes| panes.panes().len() > 1);
    }

    pub(super) fn maximized_pane(&self) -> Option<DocumentPane> {
        if self.fullscreen_pane().is_some() || self.pane_zoomed {
            self.active_pane()
        } else {
            None
        }
    }

    pub(super) fn pane_rectangles(
        &self,
        width: u16,
        height: u16,
    ) -> Vec<(DocumentPane, PreviewArea)> {
        let area = self.editor_area(width, height);
        if let Some(pane) = self.maximized_pane() {
            return vec![(pane, area)];
        }
        self.panes
            .as_ref()
            .map_or_default(|panes| panes.rectangles(area))
    }

    fn layout_panes(&mut self) -> Result<&mut DocumentPanes> {
        self.require_workspace()?;
        self.panes.as_mut().context("no split panes are open")
    }

    pub(super) fn pane_command(
        &mut self,
        command: PaneCommand,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<()> {
        ensure!(
            self.prompt.is_none() && !self.editor.prompt_active() && !self.editor.help_focused(),
            "return to a pane before running a pane command"
        );
        let count = self.command_count(state).value().unwrap_or(1);
        self.cancel_active_command(state);

        let area = self.editor_area(self.width, self.editor.source_height(self.height));
        let cells = i32::try_from(count).unwrap_or(i32::MAX);
        match command {
            PaneCommand::JumpBackward | PaneCommand::JumpForward => {
                return self.navigate_jumps(
                    matches!(command, PaneCommand::JumpForward),
                    count,
                    state,
                );
            }
            PaneCommand::Close => {
                self.require_workspace()?;
                self.close_active_pane(state)?;
            }
            PaneCommand::Only => {
                self.require_workspace()?;
                self.close_other_panes(state)?;
            }
            PaneCommand::Zoom => {
                self.require_workspace()?;
                self.toggle_pane_zoom();
                if self.pane_zoomed {
                    effects.push(Effect::Notice("Pane zoomed".into()));
                }
                return Ok(());
            }
            PaneCommand::Swap(direction) => self.layout_panes()?.swap_direction(direction, area),
            PaneCommand::Equalize => self.layout_panes()?.equalize(),
            PaneCommand::Narrower => self.layout_panes()?.resize(Axis::Vertical, -cells, area),
            PaneCommand::Wider => self.layout_panes()?.resize(Axis::Vertical, cells, area),
            PaneCommand::Shorter => self.layout_panes()?.resize(Axis::Horizontal, -cells, area),
            PaneCommand::Taller => self.layout_panes()?.resize(Axis::Horizontal, cells, area),
        }
        self.pane_zoomed = false;
        Ok(())
    }

    pub(super) fn focus_pane_by_command(&mut self, name: &str) {
        let area = self.editor_area(self.width, self.editor.source_height(self.height));
        let panes = self.panes.as_mut().unwrap();
        let previous = panes.active().view_id;
        if name == "focus-next" {
            panes.focus_next();
        } else {
            let direction = match name {
                "focus-left" => Direction::Left,
                "focus-right" => Direction::Right,
                "focus-up" => Direction::Up,
                "focus-down" => Direction::Down,
                _ => unreachable!(),
            };
            panes.focus_direction(direction, area);
        }
        self.set_page_focus(previous);
    }

    pub(super) fn split_pane(&mut self, axis: Axis, state: &SessionSnapshot) -> Result<()> {
        self.capture_stacks();
        let initial_page = self.panes.is_none();
        let mut panes = if let Some(panes) = &self.panes {
            panes.clone()
        } else {
            let buffer = state
                .workspace
                .current
                .filter(|buffer| is_document(state, *buffer))
                .context("no document is available beneath the page")?;
            let view = host_view(state).map_or(1, |view| view.view_id);
            DocumentPanes::new(view, buffer)
        };
        let manager = self
            .active_manager()
            .map(|manager| stack::manager::Manager::restore(manager.position.clone()));
        let git_layer = self.git_sidebar_pane(panes.active().view_id)
            || self.active_git_project() && self.stack_top(panes.active().view_id).is_some();
        let next = if self.pages.scope().is_some() {
            self.pages.split()?
        } else {
            self.pages.sibling()
        };
        let (source, target) = panes.split(axis);
        if let Some(position) = self.documents.view_state(source.buffer_id, source.view_id) {
            self.documents
                .restore_view(target.buffer_id, target.view_id, &position)?;
        }
        let mut previous = std::mem::replace(&mut self.pages, next);
        previous.set_focused(false);
        self.other_pages.insert(source.view_id, previous);
        self.panes = Some(panes);
        self.pane_zoomed = false;
        if initial_page {
            self.record_page_split(source.view_id);
        }
        if self.pages.scope().is_some() {
            self.record_page_split(target.view_id);
        }
        if let Some(manager) = manager {
            self.split_manager(target.view_id, manager);
        } else if let PaneSurface::Excerpts(id) = self.pane_surface(source.view_id) {
            self.split_excerpts(id, target.view_id);
        } else if git_layer {
            self.split_git_layer(source.view_id, target.view_id);
        }
        self.initialize_stack(target);
        if let Some(id) = self.stack_top(source.view_id) {
            self.keep_layer(id);
        }
        let inserted = self.stack.layers[&target.view_id]
            .iter()
            .map(|layer| layer.id)
            .collect();
        self.record_insert(inserted, source.view_id);
        self.pages.set_source_buffer(Some(target.buffer_id));
        self.page_count.clear();
        Ok(())
    }

    pub(super) fn remove_pane_view(&mut self, view_id: u64) {
        self.stack.forget(view_id);
        self.remove_git_project_view(view_id);
        self.documents.remove_view(view_id);
        self.positions.retain(|(_, view), _| *view != view_id);
        self.initial_lines.retain(|(_, view), _| *view != view_id);
        if matches!(self.prompt, Some(PromptTarget::Text(TextTarget::Document(pane), ..)) if pane.view_id == view_id)
        {
            self.prompt = None;
            self.editor.close_external_prompt();
        }
        if matches!(self.clipboard, Some((TextTarget::Document(pane), ..)) if pane.view_id == view_id)
        {
            self.clipboard = None;
        }
        if self.hits.drag.is_some_and(|pane| pane.view_id == view_id) {
            self.hits.drag = None;
        }
        if self.page_drag == Some(view_id) {
            self.page_drag = None;
        }
    }

    pub(super) fn close_pane(&mut self, view_id: u64) -> bool {
        let Some(panes) = &mut self.panes else {
            return false;
        };
        let previous = panes.active().view_id;
        if !panes.close(view_id) {
            return false;
        }
        self.pane_zoomed = false;
        self.set_page_focus(previous);
        if let Some(pages) = self.other_pages.remove(&view_id) {
            pages.discard();
        }
        self.remove_pane_view(view_id);
        true
    }

    pub(crate) fn resize_pages(&mut self, width: u16, height: u16) {
        let active = self.active_pane();
        if active.is_none() {
            self.pages.resize(
                u16::try_from(self.editor_area(width, height).width)
                    .expect("the editor area fits the terminal width"),
                height,
            );
            return;
        }
        for (pane, area) in self.pane_rectangles(width, height) {
            self.layout_manager(pane.view_id, area.height);
            if let Some(pages) = self.pages_mut(pane.view_id) {
                pages.resize(
                    u16::try_from(area.width).expect("the pane fits the terminal width"),
                    u16::try_from(area.height).expect("the pane fits the terminal height") + 1,
                );
            }
        }
    }

    pub(super) fn pages_mut(&mut self, view_id: u64) -> Option<&mut Pages> {
        if self
            .active_pane()
            .is_some_and(|pane| pane.view_id == view_id)
        {
            Some(&mut self.pages)
        } else {
            self.other_pages.get_mut(&view_id)
        }
    }

    pub(super) fn page_mouse(
        &mut self,
        event: &MouseEvent,
        state: &SessionSnapshot,
    ) -> Result<Option<PageMouseHit>> {
        let scroll_lines = state.editor_options.scroll_lines;
        let dragging = matches!(event.kind, MouseKind::Drag | MouseKind::Release);
        if dragging && self.hits.drag.is_some() {
            return Ok(None);
        }
        let height = self.editor.source_height(self.height);
        let areas = self.pane_rectangles(self.width, height);
        if areas.is_empty() {
            let area = self.editor_area(self.width, height);
            let event = MouseEvent {
                column: event.column.saturating_sub(
                    u16::try_from(area.x).expect("the sidebar starts within the terminal width"),
                ),
                ..*event
            };
            return Ok(self.pages.mouse(&event, scroll_lines));
        }
        let x = usize::from(event.column);
        let y = usize::from(event.row);
        let hit = areas.into_iter().find(|(pane, area)| {
            if dragging && self.page_drag.is_some() {
                self.page_drag == Some(pane.view_id)
            } else {
                area.contains(x, y)
            }
        });
        if event.kind == MouseKind::Release {
            self.page_drag = None;
        }
        let Some((pane, area)) = hit else {
            return Ok(None);
        };
        let pressing = matches!(event.kind, MouseKind::Press | MouseKind::DoubleClick);
        if pressing
            && self.active_pane() != Some(pane)
            && (self.prompt.is_some() || self.active_draft().is_some())
        {
            return Ok(Some(PageMouseHit::Handled));
        }
        let local = MouseEvent {
            kind: event.kind,
            column: u16::try_from(x.saturating_sub(area.x).min(area.width.saturating_sub(1)))
                .expect("the mouse column is within the pane width"),
            row: u16::try_from(y.saturating_sub(area.y).min(area.height.saturating_sub(1)))
                .expect("the mouse row is within the pane height"),
        };
        let surface = self.pane_surface(pane.view_id);
        let hit = if matches!(surface, PaneSurface::Manager(_)) {
            if !state.editor_options.mouse || (dragging && self.page_drag.is_none()) {
                return Ok(Some(PageMouseHit::Handled));
            }
            if let Some((manager, layers)) = self.stack.manager_rows(pane.view_id) {
                manager.mouse(&local, layers, scroll_lines);
            }
            PageMouseHit::Handled
        } else if let PaneSurface::Excerpts(id) = surface {
            if state.editor_options.mouse {
                self.stack
                    .excerpts
                    .get_mut(&id)
                    .context("excerpts are no longer available")?
                    .mouse(event, scroll_lines, &mut self.documents)?;
            }
            PageMouseHit::Handled
        } else if matches!(surface, PaneSurface::Page) {
            let Some(hit) = self
                .pages_mut(pane.view_id)
                .and_then(|pages| pages.mouse(&local, scroll_lines))
            else {
                return Ok(None);
            };
            hit
        } else {
            return Ok(None);
        };
        if pressing {
            self.focus_pane(pane.view_id);
            self.page_drag = Some(pane.view_id);
        }
        Ok(Some(hit))
    }
}
