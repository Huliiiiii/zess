use super::*;
use zess_protocol::workspace_view::PanePosition;

struct Origin {
    view: u64,
    below: Option<u64>,
}

enum Change {
    Insert(Vec<u64>),
    Move(Vec<(Origin, u64)>),
    Remove(Vec<(Origin, Layer)>),
}

impl Change {
    fn restores_pane(&self, view: u64) -> bool {
        match self {
            Self::Insert(_) => false,
            Self::Move(entries) => entries.iter().any(|(origin, _)| origin.view == view),
            Self::Remove(entries) => entries.iter().any(|(origin, _)| origin.view == view),
        }
    }
}

pub(super) struct Edit {
    change: Change,
    closed: Vec<PanePosition>,
    focus: Option<u64>,
}

impl StackState {
    pub(in crate::workbench) fn invalidate_document(&mut self, buffer_id: u64) {
        let valid = |content: &mut LayerContent| match content {
            LayerContent::Document { buffer_id: id, .. } => *id != buffer_id,
            LayerContent::ProjectDiff {
                buffer_ids,
                position,
            } => {
                buffer_ids.retain(|&id| id != buffer_id);
                position.documents.remove(&buffer_id);
                true
            }
            _ => true,
        };
        self.registers.retain(|_, entries| {
            entries.retain_mut(valid);
            !entries.is_empty()
        });
        let mut invalid = Vec::new();
        for edit in &mut self.undo {
            if let Change::Remove(entries) = &mut edit.change {
                for (_, layer) in entries {
                    if !valid(&mut layer.content) {
                        invalid.push(layer.id);
                    }
                }
            }
        }
        self.forget_layers(&invalid);
    }

    pub(in crate::workbench) fn forget_layers(&mut self, ids: &[u64]) {
        if ids.is_empty() {
            return;
        }
        let mut closed = Vec::new();
        self.undo.retain_mut(|edit| {
            let keep = match &mut edit.change {
                Change::Move(entries) => {
                    entries.retain(|(_, id)| !ids.contains(id));
                    !entries.is_empty()
                }
                Change::Insert(inserted) => {
                    inserted.retain(|id| !ids.contains(id));
                    !inserted.is_empty()
                }
                Change::Remove(entries) => {
                    entries.retain(|(_, layer)| !ids.contains(&layer.id));
                    !entries.is_empty()
                }
            };
            closed.extend(
                edit.closed
                    .extract_if(.., |pane| !edit.change.restores_pane(pane.view_id)),
            );
            keep
        });
        for pane in closed {
            self.remember_closed_pane(pane);
        }
    }

    pub(super) fn remember_closed_pane(&mut self, pane: PanePosition) {
        // Navigation can close a pane that an earlier move left nonempty.
        if let Some(edit) = self
            .undo
            .iter_mut()
            .rev()
            .find(|edit| edit.change.restores_pane(pane.view_id))
        {
            edit.closed.push(pane);
        }
    }

    fn origins(&self, ids: &[u64]) -> Vec<Origin> {
        let mut origins = Vec::new();
        for (&view, layers) in &self.layers {
            let mut below = None;
            for layer in layers {
                if ids.contains(&layer.id) {
                    origins.push(Origin { view, below });
                } else {
                    below = Some(layer.id);
                }
            }
        }
        origins
    }

    fn restore_layers(&mut self, entries: impl DoubleEndedIterator<Item = (Origin, Layer)>) {
        // Adjacent layers share the same anchor. Insert the topmost first.
        for (Origin { view, below }, layer) in entries.rev() {
            let layers = self.layers.entry(view).or_default();
            let at = below
                .and_then(|id| layers.iter().position(|l| l.id == id))
                .map_or(0, |index| index + 1);
            layers.insert(at, layer);
        }
    }
}

impl Workbench {
    pub(in crate::workbench) fn record_insert(&mut self, ids: Vec<u64>, previous_focus: u64) {
        if !ids.is_empty() {
            self.stack.undo.push(Edit {
                change: Change::Insert(ids),
                closed: Vec::new(),
                focus: (self.active_pane().unwrap().view_id != previous_focus)
                    .then_some(previous_focus),
            });
        }
    }

    fn closed_panes(&self) -> Vec<PanePosition> {
        let layout = self.panes.as_ref().unwrap();
        let empty: Vec<_> = layout
            .panes()
            .into_iter()
            .filter(|pane| self.stack.layers[&pane.view_id].is_empty())
            .map(|pane| pane.view_id)
            .collect();
        match empty.as_slice() {
            [] => Vec::new(),
            [view] => vec![layout.pane_position(*view)],
            _ => {
                // Each collapse changes the sibling of the next pane to be closed.
                let mut layout = layout.clone();
                let mut closed = Vec::new();
                for view in empty {
                    closed.push(layout.pane_position(view));
                    layout.close(view);
                }
                closed
            }
        }
    }

    pub(super) fn move_layers(
        &mut self,
        source: u64,
        ids: &[u64],
        target: u64,
        index: usize,
        previous_focus: u64,
    ) -> Result<()> {
        let unchanged = source == target
            && self.stack.layers[&source][index..index + ids.len()]
                .iter()
                .all(|layer| ids.contains(&layer.id));
        if unchanged {
            return Ok(());
        }
        let origins = self.stack.origins(ids);
        let moved = self.stack.remove(ids);
        let entries = origins
            .into_iter()
            .zip(moved.iter().map(|layer| layer.id))
            .collect();
        self.stack
            .layers
            .get_mut(&target)
            .unwrap()
            .splice(index..index, moved);
        if self.stack.layers[&source].is_empty() {
            self.focus_pane(target);
        }
        let closed = self.closed_panes();
        self.project_stacks()?;
        self.stack.undo.push(Edit {
            change: Change::Move(entries),
            closed,
            focus: (self.active_pane().unwrap().view_id != previous_focus)
                .then_some(previous_focus),
        });
        Ok(())
    }

    pub(super) fn detach_layers(&mut self, ids: &[u64], cache_page: bool) -> Result<()> {
        let previous_focus = self.active_pane().unwrap().view_id;
        let origins = self.stack.origins(ids);
        if origins.is_empty() {
            return Ok(());
        }
        let mut removed = self.stack.remove(ids);
        if cache_page {
            // The cached view may already be open again when the removal is undone.
            let [
                Layer {
                    content: LayerContent::Page(page),
                    ..
                },
            ] = removed.as_mut_slice()
            else {
                unreachable!("only a single page can be cached on close");
            };
            **page = self.pages.clone_stack_position(page);
            self.pages.cache_stack_top();
        }
        let closed = self.closed_panes();
        self.project_stacks()?;
        if !cache_page {
            self.release_removed_pages(&removed);
        }
        self.stack.undo.push(Edit {
            change: Change::Remove(origins.into_iter().zip(removed).collect()),
            closed,
            focus: (self.active_pane().unwrap().view_id != previous_focus)
                .then_some(previous_focus),
        });
        Ok(())
    }

    pub(super) fn check_restore<'a>(
        &self,
        entries: impl Iterator<Item = &'a LayerContent>,
    ) -> Result<()> {
        for entry in entries {
            let buffers = match entry {
                LayerContent::Document { buffer_id, .. } => std::slice::from_ref(buffer_id),
                LayerContent::ProjectDiff { buffer_ids, .. } => buffer_ids.as_slice(),
                _ => continue,
            };
            for &id in buffers {
                ensure!(
                    !self.documents.is_reloading(id),
                    "Document {id} is reloading."
                );
            }
        }
        Ok(())
    }

    pub(super) fn undo_stack(
        &mut self,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<()> {
        let edit = self.stack.undo.last().context("no stack edit to undo")?;
        if let Change::Remove(entries) = &edit.change {
            self.check_restore(entries.iter().map(|(_, layer)| &layer.content))?;
        }
        if let Change::Insert(ids) = &edit.change {
            if self
                .stack
                .layers
                .values()
                .flatten()
                .all(|layer| ids.contains(&layer.id))
            {
                let pane = self.active_pane().context("no active pane")?;
                self.request_stack_exit(pane, false, state, effects);
                return Ok(());
            }
            self.check_removal(ids, false, state, effects)?;
        }
        let edit = self
            .stack
            .undo
            .pop()
            .expect("the checked edit is still on the undo stack");
        for position in edit.closed.into_iter().rev() {
            let view = self.panes.as_mut().unwrap().restore_pane(position);
            let mut pages = self.pages.sibling();
            pages.set_focused(false);
            self.other_pages.insert(view, pages);
        }
        let mut removed = Vec::new();
        match edit.change {
            Change::Insert(ids) => removed = self.stack.remove(&ids),
            Change::Move(entries) => {
                let ids = entries.iter().map(|(_, id)| *id).collect::<Vec<_>>();
                let mut moved = self
                    .stack
                    .remove(&ids)
                    .into_iter()
                    .map(|layer| (layer.id, layer))
                    .collect::<BTreeMap<_, _>>();
                self.stack
                    .restore_layers(entries.into_iter().map(|(origin, id)| {
                        (
                            origin,
                            moved
                                .remove(&id)
                                .expect("the moved layer is still live when its move is undone"),
                        )
                    }));
            }
            Change::Remove(entries) => self.stack.restore_layers(entries.into_iter()),
        }
        if let Some(view) = edit.focus {
            self.focus_pane(view);
        }
        self.project_stacks()?;
        self.release_removed_pages(&removed);
        Ok(())
    }

    fn release_removed_pages(&mut self, removed: &[Layer]) {
        for layer in removed {
            if let LayerContent::Page(page) = &layer.content {
                let model = page.model_id();
                let last = !self.stack.layers.values().flatten().any(|layer| {
                    let LayerContent::Page(other) = &layer.content else {
                        return false;
                    };
                    other.model_id() == model
                });
                let subscribed_copy = self.stack.layers.iter().any(|(&view, layers)| {
                    let Some(LayerContent::Page(visible)) =
                        layers.last().map(|layer| &layer.content)
                    else {
                        return false;
                    };
                    visible.model_id() == model
                        && self
                            .pane_pages(view)
                            .is_some_and(|pages| pages.subscription().is_some())
                });
                self.pages.discard_stack_page(page, last, subscribed_copy);
            }
        }
    }
}
