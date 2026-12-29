use super::*;
use zess_text::TrackedJump;

#[derive(PartialEq)]
pub(in crate::workbench) struct JumpLocation {
    view: u64,
    layer: u64,
    position: Position,
}

#[derive(PartialEq)]
enum Position {
    Document { buffer: u64, jump: TrackedJump },
    Item(crate::pages::ItemJumpOrigin),
    Git(Box<git::GitJump>),
    Excerpts(Option<Box<crate::workbench::excerpts::ExcerptJump>>),
}

pub(in crate::workbench) enum JumpRestore {
    Restored,
    Unavailable,
    Waiting,
}

#[derive(Default)]
pub(super) struct JumpHistory {
    backward: Vec<JumpLocation>,
    forward: Vec<JumpLocation>,
    // Only layers folded by a backward jump may be recreated by navigation.
    folded: BTreeSet<u64>,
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
            .retain(|id| self.backward.iter().any(|jump| jump.layer == *id));
    }

    const fn direction(&mut self, forward: bool) -> &mut Vec<JumpLocation> {
        if forward {
            &mut self.forward
        } else {
            &mut self.backward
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
    pub(in crate::workbench) fn page_jump_location(
        &mut self,
        pane: DocumentPane,
        source_item: Option<crate::pages::ItemJumpOrigin>,
    ) -> Option<JumpLocation> {
        let view = pane.view_id;
        self.initialize_stack(pane);
        self.page_navigation(pane);
        Some(JumpLocation {
            view,
            layer: self.stack_top(view)?,
            position: Position::Item(source_item?),
        })
    }

    pub(in crate::workbench) fn jump_location(&mut self) -> Option<JumpLocation> {
        self.pane_jump_location(self.active_pane()?)
    }

    pub(in crate::workbench) fn pane_jump_location(
        &mut self,
        pane: DocumentPane,
    ) -> Option<JumpLocation> {
        if !self.workspace_available() {
            return None;
        }
        self.initialize_stack(pane);
        self.page_navigation(pane);
        let view = pane.view_id;
        let layer = self.stack_top(view)?;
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
            PaneSurface::Page => Position::Item(self.pane_pages(view)?.item_jump_origin(None)?),
            PaneSurface::Document { buffer_id } => {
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

    pub(in crate::workbench) fn record_jump(&mut self, origin: Option<JumpLocation>) {
        let Some(origin) = origin else {
            return;
        };
        if self.stack_top(origin.view) == Some(origin.layer)
            && self.jump_location().is_none_or(|current| current == origin)
        {
            return;
        }
        self.stack
            .jumps
            .entry(origin.view)
            .or_default()
            .record(origin);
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
        let Position::Document { buffer, .. } = origin.position else {
            return Ok(());
        };
        if self.stack_top(origin.view) == Some(origin.layer)
            || !self.stack.layers[&origin.view]
                .iter()
                .any(|layer| layer.id == origin.layer && layer.temporary)
            || self.documents.is_modified(buffer, state)
            || self.documents.synchronized_version(buffer).is_none()
            || self.documents.is_reloading(buffer)
        {
            return Ok(());
        }
        self.stack.remove(&[origin.layer]);
        self.stack
            .jumps
            .entry(origin.view)
            .or_default()
            .folded
            .insert(origin.layer);
        self.restore_hidden_views()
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

    fn restore_jump(
        &mut self,
        target: &JumpLocation,
        state: &SessionSnapshot,
    ) -> Result<JumpRestore> {
        let view = target.view;
        let layer = target.layer;
        let live = self.stack_layer_view(layer) == Some(view);
        match &target.position {
            Position::Document { buffer, jump } => {
                if !self.documents.contains(*buffer)
                    || !is_document(state, *buffer)
                    || self.documents.is_reloading(*buffer)
                {
                    return Ok(JumpRestore::Unavailable);
                }
                if live {
                    self.reveal_stack_layer(layer)?;
                    if matches!(self.pane_surface(view), PaneSurface::Comparison) {
                        self.close_document_comparison();
                    }
                } else if self
                    .stack
                    .jumps
                    .get_mut(&view)
                    .is_some_and(|history| history.folded.remove(&layer))
                {
                    self.capture_stacks();
                    self.stack.layers.get_mut(&view).unwrap().push(Layer {
                        id: layer,
                        temporary: true,
                        content: LayerContent::Document {
                            buffer_id: *buffer,
                            position: None,
                        },
                    });
                    self.project_stacks()?;
                } else {
                    return Ok(JumpRestore::Unavailable);
                }
                self.documents.edit(*buffer, view, |text| {
                    text.restore_jump(view, jump);
                    Ok(TextEffect::default())
                })?;
            }
            _ if !live => return Ok(JumpRestore::Unavailable),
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
            Position::Excerpts(None) => {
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
        Ok(JumpRestore::Restored)
    }

    pub(in crate::workbench) fn cancel_jump_replay(&mut self) {
        if let Some(replay) = self.stack.replay.take() {
            self.cancel_pending_git_jump();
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
        origin: JumpLocation,
        forward: bool,
        state: &SessionSnapshot,
    ) -> Result<()> {
        if !forward {
            self.fold_jump_layer(&origin, state)?;
        }
        self.stack
            .jumps
            .entry(origin.view)
            .or_default()
            .direction(!forward)
            .push(origin);
        Ok(())
    }

    pub(in crate::workbench) fn navigate_jumps(
        &mut self,
        forward: bool,
        mut count: usize,
        state: &SessionSnapshot,
    ) -> Result<()> {
        while count > 0 {
            let Some(origin) = self.jump_location() else {
                break;
            };
            let view = origin.view;
            loop {
                let Some(target) = self
                    .stack
                    .jumps
                    .get_mut(&view)
                    .and_then(|history| history.direction(forward).pop())
                else {
                    return Ok(());
                };
                if target == origin {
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
