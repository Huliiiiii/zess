use std::rc::Rc;

use super::*;
use zess_plugin::StackCommand;
use zess_protocol::workspace_view::{PanePosition, pages::PageTabPosition};

struct Origin {
    view: u64,
    anchors: Rc<[u64]>,
    below: usize,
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

pub(super) struct ClosedPane {
    position: PanePosition,
    // Tabs without a parent page are not part of any layer's snapshot.
    inactive_tabs: Vec<PageTabPosition>,
}

struct Edit {
    change: Change,
    focus: Option<u64>,
}

#[derive(Default)]
pub(super) struct History {
    undo: Vec<Edit>,
    redo: Vec<Edit>,
    // Navigation can close a pane that either direction could reopen.
    // Keep its position once, until the first edit that restores it.
    closed: Vec<ClosedPane>,
}

impl History {
    pub(super) fn is_empty(&self) -> bool {
        self.undo.is_empty() && self.redo.is_empty()
    }

    fn removed_layers_mut(&mut self) -> impl Iterator<Item = &mut Layer> {
        self.undo
            .iter_mut()
            .chain(&mut self.redo)
            .filter_map(|edit| match &mut edit.change {
                Change::Remove(entries) => Some(entries),
                Change::Move(_) | Change::Insert(_) => None,
            })
            .flatten()
            .map(|(_, layer)| layer)
    }

    fn record(&mut self, edit: Edit) {
        self.undo.push(edit);
        if !self.redo.is_empty() {
            self.redo.clear();
            self.prune_closed_panes();
        }
    }

    fn prune_closed_panes(&mut self) {
        self.closed.retain(|pane| {
            self.undo
                .iter()
                .chain(&self.redo)
                .any(|edit| edit.change.restores_pane(pane.position.view_id))
        });
    }

    pub(super) fn remember_closed_pane(&mut self, pane: ClosedPane) {
        if self
            .undo
            .iter()
            .chain(&self.redo)
            .any(|edit| edit.change.restores_pane(pane.position.view_id))
        {
            self.closed.push(pane);
        }
    }

    pub(super) fn forget_layers(&mut self, ids: &[u64]) {
        if ids.is_empty() {
            return;
        }
        for edits in [&mut self.undo, &mut self.redo] {
            edits.retain_mut(|edit| match &mut edit.change {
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
            });
        }
        self.prune_closed_panes();
    }
}

impl StackState {
    pub(in crate::workbench) fn invalidate_document(&mut self, buffer_id: u64) {
        let valid = |content: &mut LayerContent| match content {
            LayerContent::Document { buffer_id: id, .. } => *id != buffer_id,
            LayerContent::ProjectEdits { .. } | LayerContent::Results { .. } => {
                !content.document_ids().any(|&id| id == buffer_id)
            }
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
        for layer in self.history.removed_layers_mut() {
            if !valid(&mut layer.content) {
                invalid.push(layer.id);
            }
        }
        self.history.forget_layers(&invalid);
    }

    fn origins(&self, ids: &[u64]) -> Vec<Origin> {
        let mut origins = Vec::new();
        for (&view, layers) in &self.layers {
            let Some(last) = layers.iter().rposition(|layer| ids.contains(&layer.id)) else {
                continue;
            };
            // Navigation may replace the nearest page. Share the ordered fallback
            // anchors across all layers leaving this pane in the same edit.
            let anchors: Rc<[u64]> = layers[..last]
                .iter()
                .filter(|layer| !ids.contains(&layer.id))
                .map(|layer| layer.id)
                .collect();
            let mut below = 0;
            for layer in &layers[..=last] {
                if ids.contains(&layer.id) {
                    origins.push(Origin {
                        view,
                        anchors: Rc::clone(&anchors),
                        below,
                    });
                } else {
                    below += 1;
                }
            }
        }
        origins
    }

    fn reverse_change(&mut self, change: Change) -> Change {
        match change {
            Change::Insert(ids) => {
                let origins = self.origins(&ids);
                Change::Remove(origins.into_iter().zip(self.remove(&ids)).collect())
            }
            Change::Remove(mut entries) => {
                // Restoring a layer explicitly keeps it available for the inverse layout edit.
                for (_, layer) in &mut entries {
                    layer.temporary = false;
                }
                let ids = entries.iter().map(|(_, layer)| layer.id).collect();
                self.restore_layers(entries.into_iter());
                Change::Insert(ids)
            }
            Change::Move(entries) => {
                let ids = entries.iter().map(|(_, id)| *id).collect::<Vec<_>>();
                let origins = self.origins(&ids);
                let moved = self.remove(&ids);
                let inverse = origins
                    .into_iter()
                    .zip(moved.iter().map(|layer| layer.id))
                    .collect();
                let mut moved = moved
                    .into_iter()
                    .map(|layer| (layer.id, layer))
                    .collect::<BTreeMap<_, _>>();
                self.restore_layers(entries.into_iter().map(|(origin, id)| {
                    let layer = moved
                        .remove(&id)
                        .expect("a recorded move should refer to a live layer");
                    (origin, layer)
                }));
                Change::Move(inverse)
            }
        }
    }

    fn restore_layers(&mut self, entries: impl DoubleEndedIterator<Item = (Origin, Layer)>) {
        // Adjacent layers share the same anchor. Insert the topmost first.
        for (
            Origin {
                view,
                anchors,
                below,
            },
            layer,
        ) in entries.rev()
        {
            let layers = self.layers.entry(view).or_default();
            let at = anchors[..below]
                .iter()
                .rev()
                .find_map(|&id| layers.iter().position(|l| l.id == id))
                .map_or(0, |index| index + 1);
            layers.insert(at, layer);
        }
    }
}

impl Workbench {
    pub(in crate::workbench) fn keep_layer(&mut self, id: u64) {
        // A layer lives either in a pane or in the edit that can restore it.
        if let Some(layer) = self
            .stack
            .layers
            .values_mut()
            .flatten()
            .chain(self.stack.history.removed_layers_mut())
            .find(|layer| layer.id == id)
        {
            layer.temporary = false;
        }
    }

    pub(in crate::workbench) fn record_insert(&mut self, ids: Vec<u64>, previous_focus: u64) {
        if !ids.is_empty() {
            self.stack.history.record(Edit {
                change: Change::Insert(ids),
                focus: (self.active_pane().unwrap().view_id != previous_focus)
                    .then_some(previous_focus),
            });
        }
    }

    pub(super) fn closed_pane(&self, position: PanePosition) -> ClosedPane {
        let inactive_tabs = self
            .pane_pages(position.view_id)
            .map_or_default(|pages| pages.tab_positions(None));
        ClosedPane {
            position,
            inactive_tabs,
        }
    }

    fn closed_panes(&self) -> Vec<ClosedPane> {
        let layout = self.panes.as_ref().unwrap();
        let empty: Vec<_> = layout
            .panes()
            .into_iter()
            .filter(|pane| self.stack.layers[&pane.view_id].is_empty())
            .map(|pane| pane.view_id)
            .collect();
        match empty.as_slice() {
            [] => Vec::new(),
            [view] => vec![self.closed_pane(layout.pane_position(*view))],
            _ => {
                // Each collapse changes the sibling of the next pane to be closed.
                let mut layout = layout.clone();
                let mut closed = Vec::new();
                for view in empty {
                    closed.push(self.closed_pane(layout.pane_position(view)));
                    layout.close(view);
                }
                closed
            }
        }
    }

    pub(super) fn move_to_pane(
        &mut self,
        source: u64,
        ids: &[u64],
        state: &SessionSnapshot,
        destination: impl FnOnce(&mut Self) -> Result<u64>,
    ) -> Result<()> {
        self.stack.protect_editors(|_, id| ids.contains(&id))?;
        if self.stack.layers[&source].len() == ids.len() {
            self.check_stack_move(state, |view, _| view == source)?;
        }
        let focus = self.active_pane().unwrap().view_id;
        let target = destination(self)?;
        let index = self.stack.layers[&target].len();
        self.move_layers(source, ids, target, index, focus)
    }

    pub(super) fn move_layers(
        &mut self,
        source: u64,
        ids: &[u64],
        target: u64,
        index: usize,
        previous_focus: u64,
    ) -> Result<()> {
        self.stack.protect_editors(|_, id| ids.contains(&id))?;
        let unchanged = source == target
            && self.stack.layers[&source][index..index + ids.len()]
                .iter()
                .all(|layer| ids.contains(&layer.id));
        if unchanged {
            return Ok(());
        }
        let origins = self.stack.origins(ids);
        let mut moved = self.stack.remove(ids);
        for layer in &mut moved {
            layer.temporary = false;
        }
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
        self.project_stack_edit()?;
        self.stack.history.record(Edit {
            change: Change::Move(entries),
            focus: (self.active_pane().unwrap().view_id != previous_focus)
                .then_some(previous_focus),
        });
        Ok(())
    }

    pub(super) fn detach_layers(
        &mut self,
        ids: &[u64],
        state: &SessionSnapshot,
        removal: Removal<'_>,
    ) -> Result<()> {
        let previous_focus = self.active_pane().unwrap().view_id;
        let origins = self.stack.origins(ids);
        if origins.is_empty() {
            return Ok(());
        }
        let cache_page = matches!(removal, Removal::CachePage);
        self.check_removal(ids, state, removal)?;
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
        self.project_stack_edit()?;
        if !cache_page {
            self.release_removed_pages(&removed);
        }
        self.stack.history.record(Edit {
            change: Change::Remove(origins.into_iter().zip(removed).collect()),
            focus: (self.active_pane().unwrap().view_id != previous_focus)
                .then_some(previous_focus),
        });
        Ok(())
    }

    pub(super) fn check_restore<'a>(
        &self,
        entries: impl Iterator<Item = &'a LayerContent>,
    ) -> Result<()> {
        for content in entries {
            for &id in content.document_ids() {
                ensure!(
                    !self.documents.is_reloading(id),
                    "Document {id} is reloading."
                );
            }
            if let LayerContent::Document {
                buffer_id,
                position: Some(position),
            } = content
            {
                ensure!(
                    position.primary < position.ranges.len(),
                    "invalid primary selection"
                );
                ensure!(
                    position.mode != "insert"
                        || self
                            .documents
                            .text(*buffer_id)
                            .is_none_or(|text| !text.readonly()),
                    "Document {buffer_id} is read-only."
                );
            }
        }
        Ok(())
    }

    fn project_stack_edit(&mut self) -> Result<()> {
        let closed = self.closed_panes();
        self.project_stacks()?;
        self.stack.history.closed.extend(closed);
        Ok(())
    }

    pub(super) fn replay_stack(
        &mut self,
        command: StackCommand,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<()> {
        let history = &self.stack.history;
        let edit = match command {
            StackCommand::Undo => history.undo.last().context("no stack edit to undo")?,
            StackCommand::Redo => history.redo.last().context("no stack edit to redo")?,
            _ => unreachable!("only history commands replay stack edits"),
        };
        let previous_focus = self.active_pane().context("no active pane")?;
        match &edit.change {
            Change::Remove(entries) => {
                self.check_restore(entries.iter().map(|(_, layer)| &layer.content))?;
            }
            Change::Insert(ids) => {
                self.check_removal(ids, state, Removal::Close)?;
                if self
                    .stack
                    .layers
                    .values()
                    .flatten()
                    .all(|layer| ids.contains(&layer.id))
                {
                    self.request_stack_exit(previous_focus, false, state, effects);
                    return Ok(());
                }
            }
            Change::Move(entries) => self.check_stack_move(state, |view, id| {
                entries
                    .iter()
                    .any(|(origin, moved)| *moved == id && origin.view != view)
            })?,
        }

        let history = &mut self.stack.history;
        let edit = if command == StackCommand::Undo {
            history.undo.pop()
        } else {
            history.redo.pop()
        }
        .expect("the checked edit should still be on the history stack");
        let closed = history
            .closed
            .extract_if(.., |pane| edit.change.restores_pane(pane.position.view_id))
            .collect::<Vec<_>>();
        for pane in closed.into_iter().rev() {
            let view = self.panes.as_mut().unwrap().restore_pane(pane.position);
            self.pane_zoomed = false;
            let mut pages = self.pages.sibling();
            pages.set_focused(false);
            pages.restore_tabs(pane.inactive_tabs);
            self.other_pages.insert(view, pages);
        }
        let change = self.stack.reverse_change(edit.change);
        if let Some(view) = edit.focus {
            self.focus_pane(view);
        }
        self.project_stack_edit()?;
        if let Change::Remove(entries) = &change {
            self.release_removed_pages(entries.iter().map(|(_, layer)| layer));
        }

        let inverse = Edit {
            change,
            focus: (self.active_pane().unwrap().view_id != previous_focus.view_id)
                .then_some(previous_focus.view_id),
        };
        if command == StackCommand::Undo {
            self.stack.history.redo.push(inverse);
        } else {
            self.stack.history.undo.push(inverse);
        }
        Ok(())
    }

    pub(super) fn release_removed_pages<'a>(
        &mut self,
        removed: impl IntoIterator<Item = &'a Layer>,
    ) {
        for layer in removed {
            if let LayerContent::Page(page) = &layer.content {
                let model = page.model_id();
                let last = !std::iter::once(&self.pages)
                    .chain(self.other_pages.values())
                    .flat_map(Pages::pane_positions)
                    .any(|other| other.model_id() == model);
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
