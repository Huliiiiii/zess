use super::*;
use crate::pages::ItemJumpOrigin;
use zess_protocol::workspace_view::pages::PagePosition;
use zess_text::TrackedJump;

#[derive(PartialEq)]
pub(in crate::workbench) struct JumpLocation {
    view: u64,
    layer: u64,
    position: Position,
}

#[derive(PartialEq)]
enum Position {
    Document {
        buffer: u64,
        jump: TrackedJump,
    },
    Item(ItemJumpOrigin),
    Layer,
    Covered {
        child: u64,
        item: Option<ItemJumpOrigin>,
        sidebar: Option<u64>,
    },
    PreviewList,
    Git(Box<git::GitJump>),
    Excerpts(Option<Box<crate::workbench::excerpts::ExcerptJump>>),
}

impl Position {
    const fn item(&self) -> Option<&ItemJumpOrigin> {
        match self {
            Self::Covered {
                item: Some(item), ..
            }
            | Self::Item(item) => Some(item),
            _ => None,
        }
    }
}

enum Folded {
    Document,
    Page {
        position: Box<PagePosition>,
        sidebar: Option<u64>,
    },
}

#[derive(Default)]
pub(super) struct JumpHistory {
    backward: Vec<JumpLocation>,
    forward: Vec<JumpLocation>,
    // Only layers folded by a backward jump may be recreated by navigation.
    folded: BTreeMap<u64, Folded>,
}

impl JumpHistory {
    fn record(&mut self, origin: JumpLocation) {
        // Match Helix's bounded jump list. Each retained selection follows edits.
        const CAPACITY: usize = 30;
        self.forward.clear();
        if self.backward.last() != Some(&origin) {
            if self.backward.len() == CAPACITY {
                self.backward.remove(0);
            }
            self.backward.push(origin);
        }
        self.folded
            .retain(|id, _| self.backward.iter().any(|jump| jump.layer == *id));
    }

    const fn direction(&mut self, forward: bool) -> &mut Vec<JumpLocation> {
        if forward {
            &mut self.forward
        } else {
            &mut self.backward
        }
    }
}

/// A jump keeps its origin until the destination is ready. Cancelling the
/// jump leaves both history stacks unchanged.
pub(in crate::workbench) enum CursorNavigation {
    Move,
    Jump {
        view: u64,
        origin: Option<JumpLocation>,
    },
    Restore {
        origin: JumpLocation,
        forward: bool,
    },
}

impl CursorNavigation {
    pub(in crate::workbench) const fn source(&self) -> Option<&JumpLocation> {
        match self {
            Self::Jump { origin, .. } => origin.as_ref(),
            Self::Move | Self::Restore { .. } => None,
        }
    }
}

pub(super) struct Replay {
    origin: JumpLocation,
    target: JumpLocation,
    forward: bool,
    count: usize,
}

impl Workbench {
    pub(in crate::workbench) fn open_focused_page(
        &mut self,
        request: &HostRequest,
        item: Option<ItemJumpOrigin>,
    ) -> Result<()> {
        // A sidebar opens History over its paired pane, even when that pane is
        // still loading and has no text location to track.
        let sidebar = self.focused_sidebar_layer();
        self.focus_git_sidebar(false);
        let origin = self.active_pane().and_then(|pane| {
            self.initialize_stack(pane);
            self.page_navigation(pane);
            Some((pane.view_id, self.stack_top(pane.view_id)?))
        });
        if !self.pages.request(request, 1) || !self.pages.is_git_history() {
            return Ok(());
        }
        self.sync_stack_pages()?;
        if let Some((view, layer)) = origin
            && let Some(child) = self
                .stack
                .layers
                .get_mut(&view)
                .and_then(|layers| layers.last_mut())
            && child.id != layer
            && matches!(&child.content, LayerContent::Page(page) if Some(page.page_id) == self.pages.active_page_id())
        {
            child.temporary = true;
            let position = Position::Covered {
                child: child.id,
                item,
                sidebar,
            };
            self.finish_navigation(CursorNavigation::Jump {
                view,
                origin: Some(JumpLocation {
                    view,
                    layer,
                    position,
                }),
            });
        }
        Ok(())
    }

    pub(in crate::workbench) fn finish_preview_navigation(&mut self) {
        if self.pages.take_preview_jump()
            && let Some(pane) = self.active_pane()
            && let Some(layer) = self.stack_top(pane.view_id)
        {
            self.finish_navigation(CursorNavigation::Jump {
                view: pane.view_id,
                origin: Some(JumpLocation {
                    view: pane.view_id,
                    layer,
                    position: Position::PreviewList,
                }),
            });
        }
    }

    pub(in crate::workbench) fn begin_page_jump(
        &mut self,
        pane: DocumentPane,
        source_item: Option<ItemJumpOrigin>,
    ) -> CursorNavigation {
        let view = pane.view_id;
        self.initialize_stack(pane);
        self.page_navigation(pane);
        let source = source_item
            .zip(self.stack_top(view))
            .map(|(item, layer)| JumpLocation {
                view,
                layer,
                position: Position::Item(item),
            });
        CursorNavigation::Jump {
            view,
            origin: source,
        }
    }

    pub(in crate::workbench) fn record_layer_jump(&mut self, view: u64, layer: u64) {
        self.stack
            .jumps
            .entry(view)
            .or_default()
            .record(JumpLocation {
                view,
                layer,
                position: Position::Layer,
            });
    }

    pub(in crate::workbench) fn restore_editor_history(&mut self) {
        for (&view, layers) in &self.stack.layers {
            if let Some(layer) = layers
                .last()
                .and_then(|layer| layer.content.editor_source())
            {
                self.stack
                    .jumps
                    .entry(view)
                    .or_default()
                    .record(JumpLocation {
                        view,
                        layer,
                        position: Position::Layer,
                    });
            }
        }
    }

    fn jump_location(&mut self) -> Option<JumpLocation> {
        let pane = self.active_pane()?;
        let view = pane.view_id;
        self.pane_jump_location(pane).or_else(|| {
            Some(JumpLocation {
                view,
                layer: self.stack_top(view)?,
                position: Position::Layer,
            })
        })
    }

    fn pane_jump_location(&mut self, pane: DocumentPane) -> Option<JumpLocation> {
        self.initialize_stack(pane);
        self.page_navigation(pane);
        let view = pane.view_id;
        let layer = self.stack_top(view)?;
        if self.active_draft().is_some() {
            return Some(JumpLocation {
                view,
                layer,
                position: Position::Layer,
            });
        }
        let position = match self.pane_surface(view) {
            PaneSurface::Excerpts(id) => Position::Excerpts(
                self.stack
                    .excerpts
                    .get(&id)?
                    .jump(&mut self.documents)
                    .map(Box::new),
            ),
            PaneSurface::Comparison | PaneSurface::ProjectDiff => {
                Position::Git(Box::new(self.git_jump_location(pane)?))
            }
            PaneSurface::Page => {
                let pages = self.pane_pages(view)?;
                match pages.item_jump_origin(None) {
                    Some(item) => Position::Item(item),
                    None if pages.is_git_history() => Position::Layer,
                    None => return None,
                }
            }
            PaneSurface::Document { buffer_id }
            | PaneSurface::EditorDocument(DocumentPane { buffer_id, .. }) => {
                let text = self.documents.text_for_view(pane)?;
                Position::Document {
                    buffer: buffer_id,
                    jump: text.track_jump(view),
                }
            }
            _ => return None,
        };
        Some(JumpLocation {
            view,
            layer,
            position,
        })
    }

    pub(in crate::workbench) fn begin_jump(&mut self) -> CursorNavigation {
        let pane = if self.git_sidebar_focused() {
            self.project_navigation_pane()
        } else {
            self.active_pane()
        };
        let Some(pane) = pane else {
            return CursorNavigation::Move;
        };
        CursorNavigation::Jump {
            view: pane.view_id,
            origin: self.pane_jump_location(pane),
        }
    }

    pub(in crate::workbench) fn begin_navigation(&mut self, jump: bool) -> CursorNavigation {
        if jump {
            self.begin_jump()
        } else {
            CursorNavigation::Move
        }
    }

    pub(in crate::workbench) fn begin_motion(&mut self, command: TextCommand) -> CursorNavigation {
        self.begin_navigation(command.starts_jump())
    }

    /// Synchronous targets run here. A loader keeps the same navigation until
    /// the target is ready and its selection has been applied.
    pub(in crate::workbench) fn jump<T>(
        &mut self,
        apply: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let navigation = self.begin_jump();
        let result = apply(self)?;
        self.finish_navigation(navigation);
        Ok(result)
    }

    pub(in crate::workbench) fn finish_navigation(&mut self, navigation: CursorNavigation) {
        let (view, origin) = match navigation {
            CursorNavigation::Move => return,
            CursorNavigation::Restore { origin, forward } => {
                self.stack
                    .jumps
                    .entry(origin.view)
                    .or_default()
                    .direction(!forward)
                    .push(origin);
                return;
            }
            CursorNavigation::Jump { view, origin } => (view, origin),
        };
        let pane = match self.pane_surface(view) {
            PaneSurface::Hidden => return,
            PaneSurface::EditorDocument(pane) => pane,
            _ => {
                let Some(pane) = self.panes.as_ref().and_then(|panes| panes.get(view)) else {
                    return;
                };
                pane
            }
        };
        if let Some(source) = &origin
            && self.stack_top(view) == Some(source.layer)
            && self
                .pane_jump_location(pane)
                .is_none_or(|current| current == *source)
        {
            return;
        }
        self.reveal_jump_destination(pane);
        if let Some(source) = origin {
            self.stack.jumps.entry(view).or_default().record(source);
        }
    }

    fn reveal_jump_destination(&mut self, mut pane: DocumentPane) {
        match self.pane_surface(pane.view_id) {
            PaneSurface::Document { .. } => {}
            PaneSurface::EditorDocument(active) => pane = active,
            PaneSurface::Excerpts(id) => {
                let Some(active) = self.excerpt_document(id) else {
                    return;
                };
                pane = active;
            }
            PaneSurface::ProjectDiff | PaneSurface::Comparison => {
                self.reveal_git_jump_destination(pane);
                return;
            }
            PaneSurface::Page => {
                if let Some(pages) = self.pages_mut(pane.view_id)
                    && pages.is_git_history()
                    && let Some((text, view)) = pages.preview_text()
                {
                    text.reveal_jump(view);
                }
                return;
            }
            _ => return,
        }
        if let Some(text) = self.documents.text_for_view(pane) {
            text.reveal_jump(pane.view_id);
        }
    }

    pub(in crate::workbench) fn forget_git_jumps(&mut self, layer: u64) {
        for history in self.stack.jumps.values_mut() {
            for entries in [&mut history.backward, &mut history.forward] {
                entries.retain(|entry| {
                    entry.layer != layer || !matches!(entry.position, Position::Git(_))
                });
            }
        }
    }

    pub(in crate::workbench) fn visit_jump_document(
        &mut self,
        view: u64,
        buffer_id: u64,
    ) -> Result<()> {
        let surface = self.pane_surface(view);
        if matches!(surface, PaneSurface::Document { buffer_id: current } if current == buffer_id) {
            return Ok(());
        }
        let comparison = matches!(surface, PaneSurface::Comparison);
        self.capture_stacks();
        if let Some(layer) = self.stack.layers[&view].iter().rev().find(|layer| {
            matches!(layer.content, LayerContent::Document { buffer_id: id, .. } if id == buffer_id)
                && !(comparison && self.stack_top(view) == Some(layer.id))
        }) {
            self.reveal_stack_layer(layer.id)?;
            return Ok(());
        }
        let mut layer = self.stack.layer(LayerContent::Document {
            buffer_id,
            position: None,
        });
        layer.temporary = true;
        self.stack.layers.get_mut(&view).unwrap().push(layer);
        self.project_stacks()
    }

    fn fold_jump_layer(&mut self, origin: &JumpLocation, state: &SessionSnapshot) -> Result<()> {
        let layers = &self.stack.layers[&origin.view];
        let Some(layer) = layers
            .iter()
            .find(|layer| layer.id == origin.layer && layer.temporary)
        else {
            return Ok(());
        };
        if self.stack_top(origin.view) == Some(origin.layer)
            || layers
                .iter()
                .any(|layer| layer.content.editor_source() == Some(origin.layer))
        {
            return Ok(());
        }
        let folded = match origin.position {
            Position::Document { buffer, .. } => {
                if self.documents.is_modified(buffer, state)
                    || self.documents.synchronized_version(buffer).is_none()
                    || self.documents.is_reloading(buffer)
                {
                    return Ok(());
                }
                self.stack.remove(&[origin.layer]);
                self.restore_hidden_views()?;
                Folded::Document
            }
            Position::Item(_) | Position::Layer => {
                if !matches!(layer.content, LayerContent::Page(_)) {
                    return Ok(());
                }
                let mut removed = self.stack.remove(&[origin.layer]);
                self.project_stacks()?;
                self.release_removed_pages(&removed);
                let LayerContent::Page(position) = removed.pop().unwrap().content else {
                    unreachable!("a temporary list jump belongs to a page");
                };
                let sidebar = self.focused_sidebar_layer();
                Folded::Page { position, sidebar }
            }
            _ => return Ok(()),
        };
        self.stack
            .jumps
            .entry(origin.view)
            .or_default()
            .folded
            .insert(origin.layer, folded);
        Ok(())
    }

    pub(in crate::workbench) fn cancel_search_preview(
        &mut self,
        origin: &JumpLocation,
        state: &SessionSnapshot,
    ) -> Result<()> {
        // PendingInput restores the text. A comparison also owns the outer viewport.
        if self.jump_origin_is_current(origin) {
            match &origin.position {
                Position::Git(location) => {
                    self.restore_git_jump(origin.layer, location, state)?;
                }
                Position::Excerpts(Some(location)) => {
                    if let Some(edits) = self.stack.excerpts.get_mut(&origin.layer) {
                        edits.restore_jump(location, &mut self.documents);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn unfold_jump_layer(&mut self, target: &JumpLocation) -> Result<bool> {
        let Some(folded) = self
            .stack
            .jumps
            .get_mut(&target.view)
            .and_then(|history| history.folded.remove(&target.layer))
        else {
            return Ok(false);
        };
        let content = match (folded, &target.position) {
            (Folded::Document, Position::Document { buffer, .. }) => LayerContent::Document {
                buffer_id: *buffer,
                position: None,
            },
            (Folded::Page { position, .. }, _) => LayerContent::Page(position),
            _ => return Ok(false),
        };
        self.capture_stacks();
        self.stack
            .layers
            .get_mut(&target.view)
            .unwrap()
            .push(Layer {
                id: target.layer,
                temporary: true,
                content,
            });
        self.focus_pane(target.view);
        self.project_stacks()?;
        Ok(true)
    }

    fn restore_jump(
        &mut self,
        target: &JumpLocation,
        state: &SessionSnapshot,
    ) -> Result<JumpRestore> {
        let view = target.view;
        let layer = target.layer;
        if let Position::Document { buffer, .. } = target.position
            && (!self.documents.contains(buffer)
                || !is_document(state, buffer)
                || self.documents.is_reloading(buffer))
        {
            return Ok(JumpRestore::Unavailable);
        }
        if self.stack_layer_view(layer) != Some(view) && !self.unfold_jump_layer(target)? {
            return Ok(JumpRestore::Unavailable);
        }
        match &target.position {
            Position::Document { buffer, jump } => {
                self.reveal_stack_layer(layer)?;
                if matches!(self.pane_surface(view), PaneSurface::Comparison) {
                    self.close_document_comparison();
                }
                self.documents.edit(*buffer, view, |text| {
                    text.restore_jump(view, jump);
                    Ok(TextEffect::default())
                })?;
            }
            Position::Covered {
                child,
                item,
                sidebar,
            } => {
                if self.stack_top(view) != Some(*child) {
                    return Ok(JumpRestore::Unavailable);
                }
                if let Some(item) = item
                    && let Some(LayerContent::Page(page)) = self.stack.layers[&view]
                        .iter()
                        .find(|entry| entry.id == layer)
                        .map(|entry| &entry.content)
                {
                    self.pages.restore_jump_item(page.page_id, item);
                }
                self.reveal_stack_layer(layer)?;
                if let Some(id) = sidebar
                    && let Some(view) = self.stack_layer_view(*id)
                    && self.stack_top(view) == Some(*id)
                {
                    self.focus_pane(view);
                }
            }
            Position::PreviewList => {
                if self.stack_top(view) != Some(layer) || !self.pages.return_to_list() {
                    return Ok(JumpRestore::Unavailable);
                }
            }
            Position::Item(item) => {
                let Some(LayerContent::Page(page)) = self.stack.layers[&view]
                    .iter()
                    .find(|entry| entry.id == layer)
                    .map(|entry| &entry.content)
                else {
                    return Ok(JumpRestore::Unavailable);
                };
                if !self.pages.restore_jump_item(page.page_id, item) {
                    return Ok(JumpRestore::Unavailable);
                }
                self.reveal_stack_layer(layer)?;
            }
            Position::Layer | Position::Excerpts(None) => {
                self.reveal_stack_layer(layer)?;
            }
            Position::Excerpts(Some(location)) => {
                if !self
                    .stack
                    .excerpts
                    .get_mut(&layer)
                    .is_some_and(|edits| edits.restore_jump(location, &mut self.documents))
                {
                    return Ok(JumpRestore::Unavailable);
                }
                self.reveal_stack_layer(layer)?;
            }
            Position::Git(location) => return self.restore_git_jump(layer, location, state),
        }
        Ok(match target.position.item() {
            Some(item) => self.pages.restore_history_preview(item),
            None => JumpRestore::Restored,
        })
    }

    pub(in crate::workbench) fn resume_history_jump(
        &mut self,
        state: &SessionSnapshot,
    ) -> Result<()> {
        let Some(replay) = &self.stack.replay else {
            return Ok(());
        };
        let Some(item) = replay.target.position.item() else {
            return Ok(());
        };
        if !self.jump_origin_is_current(&replay.target) {
            self.cancel_jump_replay();
            return Ok(());
        }
        match self.pages.restore_history_preview(item) {
            JumpRestore::Waiting => Ok(()),
            JumpRestore::Restored => {
                let replay = self.stack.replay.take().unwrap();
                self.commit_jump(replay.origin, replay.forward, state)?;
                self.navigate_jumps(replay.forward, replay.count - 1, state)
            }
            JumpRestore::Unavailable => {
                let replay = self.stack.replay.take().unwrap();
                self.navigate_jumps(replay.forward, replay.count, state)
            }
        }
    }

    pub(in crate::workbench) fn cancel_jump_replay(&mut self) {
        if let Some(replay) = self.stack.replay.take() {
            if replay.target.position.item().is_some() {
                if self.jump_origin_is_current(&replay.target) {
                    self.pages.focus_changed();
                }
            } else {
                self.cancel_pending_git_jump();
            }
            if let Some(history) = self.stack.jumps.get_mut(&replay.origin.view) {
                history.direction(replay.forward).push(replay.target);
            }
        }
    }

    pub(in crate::workbench) fn jump_origin_is_current(&self, origin: &JumpLocation) -> bool {
        self.active_pane()
            .is_some_and(|pane| pane.view_id == origin.view)
            && self.stack_top(origin.view) == Some(origin.layer)
    }

    pub(in crate::workbench) fn confirm_git_jump(&self, layer: u64) -> Option<&git::GitJump> {
        let replay = self.stack.replay.as_ref()?;
        let Position::Git(target) = &replay.target.position else {
            return None;
        };
        (replay.target.layer == layer
            && self.stack_layer_view(layer) == Some(replay.origin.view)
            && self.jump_origin_is_current(&replay.origin))
        .then_some(target)
    }

    pub(crate) fn poll_git_jump(&mut self, state: &SessionSnapshot) -> Result<bool> {
        let Some(replay) = self.stack.replay.as_ref() else {
            return Ok(false);
        };
        if replay.target.position.item().is_some() {
            // History previews resume on resource publication.
            return Ok(false);
        }
        if self.confirm_git_jump(replay.target.layer).is_none() {
            self.cancel_jump_replay();
            return Ok(false);
        }
        let replay = self.stack.replay.take().unwrap();
        match self.restore_jump(&replay.target, state)? {
            JumpRestore::Waiting => {
                self.stack.replay = Some(replay);
                return Ok(false);
            }
            JumpRestore::Restored => {
                self.commit_jump(replay.origin, replay.forward, state)?;
                self.navigate_jumps(replay.forward, replay.count - 1, state)?;
            }
            JumpRestore::Unavailable => {
                self.cancel_pending_git_jump();
                self.navigate_jumps(replay.forward, replay.count, state)?;
            }
        }
        Ok(true)
    }

    pub(in crate::workbench) fn skip_git_jump(&mut self, state: &SessionSnapshot) -> Result<()> {
        let replay = self
            .stack
            .replay
            .take()
            .expect("the comparison request belongs to the confirmed jump");
        self.navigate_jumps(replay.forward, replay.count, state)
    }

    fn commit_jump(
        &mut self,
        mut origin: JumpLocation,
        forward: bool,
        state: &SessionSnapshot,
    ) -> Result<()> {
        // Returning to a covered editor preserves its source in place. In
        // particular a live comparison does not need another resource request.
        if self
            .stack_top(origin.view)
            .is_some_and(|id| id != origin.layer && self.stack.is_editor(id))
        {
            origin.position = Position::Layer;
        } else if !forward {
            self.fold_jump_layer(&origin, state)?;
        }
        self.finish_navigation(CursorNavigation::Restore { origin, forward });
        Ok(())
    }

    fn folded_page_origin(&self) -> Option<JumpLocation> {
        let active = self.active_pane()?.view_id;
        let sidebar = self.focused_sidebar_layer();
        let view = match &self.stack.layers.get(&active)?.last()?.content {
            LayerContent::GitSidebar {
                target: Some(target),
                ..
            } => self.stack_layer_view(*target)?,
            _ => active,
        };
        let history = self.stack.jumps.get(&view)?;
        let child = history.forward.last()?.layer;
        let Folded::Page {
            sidebar: previous, ..
        } = history.folded.get(&child)?
        else {
            return None;
        };
        if sidebar.is_some() && *previous != sidebar {
            return None;
        }
        Some(JumpLocation {
            view,
            layer: self.stack_top(view)?,
            position: Position::Covered {
                child,
                item: None,
                sidebar,
            },
        })
    }

    fn take_jump(&mut self, origin: &JumpLocation, forward: bool) -> Option<JumpLocation> {
        let view = origin.view;
        if let Some(target) = self
            .stack
            .jumps
            .get_mut(&view)
            .and_then(|history| history.direction(forward).pop())
        {
            return Some(target);
        }
        if !forward {
            return None;
        }
        // A new jump clears the forward branch. A live editor can still
        // be reached from its source, including after a reconnect.
        let layer = self
            .stack
            .layers
            .get(&view)?
            .iter()
            .rev()
            .find(|entry| entry.content.editor_source() == Some(origin.layer))?
            .id;
        Some(JumpLocation {
            view,
            layer,
            position: Position::Layer,
        })
    }

    pub(in crate::workbench) fn navigate_jumps(
        &mut self,
        forward: bool,
        mut count: usize,
        state: &SessionSnapshot,
    ) -> Result<()> {
        while count > 0 {
            let origin = if forward {
                self.folded_page_origin().or_else(|| self.jump_location())
            } else {
                self.jump_location()
            };
            let Some(origin) = origin else {
                break;
            };
            loop {
                let Some(target) = self.take_jump(&origin, forward) else {
                    return Ok(());
                };
                if target == origin
                    || target.layer == origin.layer && target.position == Position::Layer
                {
                    continue;
                }
                match self.restore_jump(&target, state)? {
                    JumpRestore::Unavailable => {}
                    JumpRestore::Restored => {
                        self.commit_jump(origin, forward, state)?;
                        count -= 1;
                        break;
                    }
                    JumpRestore::Waiting => {
                        self.stack.replay = Some(Replay {
                            origin,
                            target,
                            forward,
                            count,
                        });
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }
}
