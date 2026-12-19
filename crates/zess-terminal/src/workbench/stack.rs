use super::*;
use history::Edit;
use manager::Manager;
use zess_protocol::workspace_view::{Layer, LayerContent, ProjectPosition, SidebarPosition};
mod commands;
mod history;
pub(super) mod manager;
mod save;

type Stacks = BTreeMap<u64, Vec<Layer>>;

#[derive(Default)]
pub(super) struct StackState {
    pub(super) layers: Stacks,
    pub(super) next_id: u64,
    // A mounted text view uses the pane's key. Covered views stay in TextBuffer
    // so edits from another pane keep their selections in sync.
    mounted: BTreeMap<u64, (u64, u64)>,
    pub(super) hidden: BTreeMap<u64, u64>,
    managers: BTreeMap<u64, Manager>,
    registers: BTreeMap<char, Vec<LayerContent>>,
    choosing_register: bool,
    register: Option<char>,
    undo: Vec<Edit>,
    saving: Option<save::PendingSave>,
}

impl StackState {
    const fn layer(&mut self, content: LayerContent) -> Layer {
        self.next_id += 1;
        Layer {
            id: self.next_id,
            content,
        }
    }

    pub(super) fn push(&mut self, view: u64, content: LayerContent) -> u64 {
        let layer = self.layer(content);
        let id = layer.id;
        self.layers.entry(view).or_default().push(layer);
        id
    }

    fn remove(&mut self, ids: &[u64]) -> Vec<Layer> {
        self.layers
            .values_mut()
            .flat_map(|layers| layers.extract_if(.., |l| ids.contains(&l.id)))
            .collect()
    }

    pub(super) fn is_initial_document(&self, view: u64) -> bool {
        self.undo.is_empty()
            && self.layers.get(&view).is_none_or(|layers| {
                matches!(
                    layers.as_slice(),
                    [Layer {
                        content: LayerContent::Document { .. },
                        ..
                    }]
                )
            })
    }

    pub(super) fn forget(&mut self, view: u64) {
        if let Some(layers) = self.layers.remove(&view) {
            self.forget_layers(&layers.iter().map(|l| l.id).collect::<Vec<_>>());
        }
        self.mounted.remove(&view);
    }
}

impl Workbench {
    pub(super) fn stack_manager(&self, view: u64) -> Option<&Manager> {
        self.stack.managers.get(&self.stack_top(view)?)
    }
    pub(super) fn active_manager(&self) -> Option<&Manager> {
        self.stack_manager(self.active_pane()?.view_id)
    }
    pub(super) fn stack_top(&self, view: u64) -> Option<u64> {
        Some(self.stack.layers.get(&view)?.last()?.id)
    }
    pub(super) fn stack_layer_view(&self, id: u64) -> Option<u64> {
        self.stack
            .layers
            .iter()
            .find_map(|(&view, layers)| layers.iter().any(|l| l.id == id).then_some(view))
    }
    fn pane_pages(&self, view: u64) -> Option<&Pages> {
        if self.active_pane()?.view_id == view {
            Some(&self.pages)
        } else {
            self.other_pages.get(&view)
        }
    }
    pub(crate) fn stack_documents(&self) -> BTreeSet<u64> {
        let mut documents = BTreeSet::new();
        for pane in self.panes.iter().flat_map(DocumentPanes::panes) {
            let Some(layers) = self.stack.layers.get(&pane.view_id) else {
                documents.insert(pane.buffer_id);
                continue;
            };
            for layer in layers {
                match &layer.content {
                    LayerContent::Document { buffer_id, .. } => {
                        documents.insert(*buffer_id);
                    }
                    LayerContent::ProjectDiff { buffer_ids, .. } => {
                        documents.extend(buffer_ids);
                        documents.extend(self.git_save_targets());
                    }
                    _ => {}
                }
            }
        }
        documents
    }

    pub(super) fn initialize_stack(&mut self, pane: DocumentPane) {
        let view = pane.view_id;
        if !self.stack.layers.contains_key(&view) {
            let id = self.stack.push(
                view,
                LayerContent::Document {
                    buffer_id: pane.buffer_id,
                    position: None,
                },
            );
            self.stack.mounted.insert(view, (id, pane.buffer_id));
        }
    }

    fn page_navigation(&mut self, pane: DocumentPane) -> bool {
        let view = pane.view_id;
        let Some(pages) = self.pages_mut(view).and_then(Pages::take_navigation) else {
            return false;
        };
        self.initialize_stack(pane);
        let layers = self.stack.layers.get_mut(&view).unwrap();
        let removed = layers
            .extract_if(.., |layer| {
                matches!(&layer.content, LayerContent::Page(position)
                    if !pages.iter().any(|p| p.page_id == position.page_id))
            })
            .map(|layer| layer.id)
            .collect::<Vec<_>>();
        self.stack.forget_layers(&removed);
        if pages.is_empty()
            && self.stack.layers[&view].is_empty()
            && let Some(layout) = &self.panes
            && layout.panes().len() > 1
        {
            self.stack.remember_closed_pane(layout.pane_position(view));
        }
        for page in pages {
            let layers = self.stack.layers.get_mut(&view).unwrap();
            if let Some(old) = layers
                .iter_mut()
                .find(|l| matches!(&l.content,LayerContent::Page(p) if p.page_id==page.page_id))
            {
                old.content = LayerContent::Page(Box::new(page));
            } else {
                self.stack.push(view, LayerContent::Page(Box::new(page)));
            }
        }
        true
    }

    pub(super) fn sync_stack_pages(&mut self) -> Result<()> {
        if self.page_document.is_some() {
            return Ok(());
        }
        let mut changed = false;
        for pane in self.panes.as_ref().map_or_default(DocumentPanes::panes) {
            changed |= self.page_navigation(pane);
        }
        if changed {
            self.project_stacks()?;
        }
        Ok(())
    }

    fn capture_layers(&self, view: u64, layers: &mut [Layer]) {
        let top = layers.last().map(|layer| layer.id);
        for layer in layers {
            match &mut layer.content {
                LayerContent::Document {
                    buffer_id,
                    position,
                } => {
                    let key = self
                        .stack
                        .hidden
                        .get(&layer.id)
                        .copied()
                        .or_else(|| (Some(layer.id) == top).then_some(view));
                    if let Some(key) = key
                        && let Some(state) = self
                            .documents
                            .view_state(*buffer_id, key)
                            .or_else(|| self.positions.get(&(*buffer_id, key)).cloned())
                    {
                        *position = Some(state);
                    }
                }
                LayerContent::Manager(position) => {
                    if let Some(manager) = self.stack.managers.get(&layer.id) {
                        position.clone_from(&manager.position);
                    }
                }
                _ => self.capture_git_layer(layer, Some(layer.id) == top),
            }
        }
    }

    fn capture_stack(&mut self, pane: DocumentPane) {
        let view = pane.view_id;
        self.initialize_stack(pane);
        self.page_navigation(pane);
        let mut layers = self.stack.layers.remove(&view).unwrap();
        self.capture_layers(view, &mut layers);
        let mut pages = self
            .pane_pages(view)
            .map_or_default(Pages::stack_positions)
            .into_iter();
        for layer in &mut layers {
            if let LayerContent::Page(position) = &mut layer.content
                && let Some(page) = pages.next()
            {
                debug_assert_eq!(page.page_id, position.page_id);
                **position = page;
            }
        }
        self.stack.layers.insert(view, layers);
    }

    pub(super) fn capture_stacks(&mut self) {
        if let Some(layout) = &self.panes {
            for pane in layout.panes() {
                self.capture_stack(pane);
            }
        }
    }

    pub(super) fn snapshot_stacks(&self) -> Stacks {
        let mut stacks = self.stack.layers.clone();
        for (&view, layers) in &mut stacks {
            self.capture_layers(view, layers);
        }
        stacks
    }
    pub(super) fn restore_stacks(&mut self, stacks: &Stacks) {
        self.stack.layers.clone_from(stacks);
        self.stack.next_id = self
            .stack
            .next_id
            .max(stacks.values().flatten().map(|l| l.id).max().unwrap_or(0));
        self.stack.managers.clear();
        for layers in stacks.values() {
            if let Some(Layer {
                id,
                content: LayerContent::Manager(position),
                ..
            }) = layers.last()
            {
                self.stack
                    .managers
                    .insert(*id, Manager::restore(position.clone()));
            }
        }
    }
    pub(super) fn visit_document(&mut self, view: u64, buffer_id: u64) {
        if let Some(pane) = self
            .panes
            .as_ref()
            .and_then(|p| p.panes().into_iter().find(|p| p.view_id == view))
        {
            self.capture_stack(pane);
            let id = self.stack.push(
                view,
                LayerContent::Document {
                    buffer_id,
                    position: None,
                },
            );
            self.unmount_documents();
            self.stack.mounted.insert(view, (id, buffer_id));
            if let Some(pages) = self.pages_mut(view)
                && !pages.is_empty()
            {
                pages.suspend();
            }
            self.sync_git_stack();
        }
    }

    fn split_stack(&mut self, view: u64, side: Direction) -> u64 {
        let panes = self.panes.as_mut().unwrap();
        let previous = panes.active().view_id;
        let (_, target) = panes.split_at(view, side);
        self.set_page_focus(previous);
        self.stack.layers.insert(target.view_id, vec![]);
        target.view_id
    }

    fn move_document_view(&mut self, buffer: u64, from: u64, to: u64) {
        self.documents.move_view(buffer, from, to);
        if let Some(state) = self.positions.remove(&(buffer, from)) {
            self.positions.insert((buffer, to), state);
        }
        if let Some(line) = self.initial_lines.remove(&(buffer, from)) {
            self.initial_lines.insert((buffer, to), line);
        }
    }

    fn unmount_documents(&mut self) {
        let mounted = std::mem::take(&mut self.stack.mounted);
        for (view, (id, buffer)) in mounted {
            if self.stack_top(view) == Some(id) {
                self.stack.mounted.insert(view, (id, buffer));
                continue;
            }
            let hidden = self.panes.as_mut().unwrap().allocate_view();
            self.move_document_view(buffer, view, hidden);
            self.stack.hidden.insert(id, hidden);
        }
    }

    fn restore_hidden_views(&mut self) -> Result<()> {
        self.unmount_documents();
        let live: BTreeSet<_> = self.stack.layers.values().flatten().map(|l| l.id).collect();
        self.stack.managers.retain(|id, _| live.contains(id));
        self.stack.hidden.retain(|id, key| {
            if live.contains(id) {
                return true;
            }
            self.documents.remove_view(*key);
            self.positions.retain(|(_, view), _| view != key);
            self.initial_lines.retain(|(_, view), _| view != key);
            false
        });
        for layers in self.stack.layers.values() {
            for layer in layers.iter().rev().skip(1) {
                let LayerContent::Document {
                    buffer_id,
                    position: Some(position),
                } = &layer.content
                else {
                    continue;
                };
                if let std::collections::btree_map::Entry::Vacant(entry) =
                    self.stack.hidden.entry(layer.id)
                {
                    let key = self.panes.as_mut().unwrap().allocate_view();
                    entry.insert(key);
                    self.documents.open(*buffer_id);
                    if self.documents.contains(*buffer_id) {
                        self.documents
                            .restore_deferred_view(*buffer_id, key, position.clone())?;
                    } else {
                        self.positions.insert((*buffer_id, key), position.clone());
                    }
                }
            }
        }
        Ok(())
    }

    fn project_stacks(&mut self) -> Result<()> {
        self.restore_hidden_views()?;
        let mut resources = crate::pages::PageResources::default();
        let panes = self.panes.as_ref().unwrap().panes();
        let visible: BTreeSet<_> = self
            .stack
            .layers
            .values()
            .filter_map(|layers| match &layers.last()?.content {
                LayerContent::Page(p) => Some(p.page_id),
                _ => None,
            })
            .collect();
        for pane in &panes {
            if let Some(pages) = self.pages_mut(pane.view_id) {
                if pages
                    .active_page_id()
                    .is_some_and(|id| !visible.contains(&id))
                {
                    pages.suspend();
                }
                pages.take_resources(&mut resources);
            }
        }
        self.sync_git_stack();
        for pane in panes {
            let view = pane.view_id;
            let layers = &self.stack.layers[&view];
            let positions = layers
                .iter()
                .filter_map(|l| match &l.content {
                    LayerContent::Page(p) => Some(p.as_ref().clone()),
                    _ => None,
                })
                .collect();
            let top = layers.last().cloned();
            let suspended = !matches!(
                top.as_ref().map(|l| &l.content),
                Some(LayerContent::Page(_))
            );
            if let Some(pages) = self.pages_mut(view) {
                pages.set_stack_positions(positions, suspended, &mut resources);
            }
            match top {
                None => {
                    self.close_pane(view);
                }
                Some(Layer {
                    id,
                    content: LayerContent::Manager(position),
                }) => {
                    self.stack
                        .managers
                        .entry(id)
                        .or_insert_with(|| Manager::restore(position));
                }
                Some(Layer {
                    id,
                    content:
                        LayerContent::Document {
                            buffer_id,
                            position,
                        },
                }) => {
                    if self.stack.mounted.insert(view, (id, buffer_id)).is_some() {
                        continue;
                    }
                    self.panes.as_mut().unwrap().set_buffer(view, buffer_id);
                    self.documents.open(buffer_id);
                    if let Some(pages) = self.pages_mut(view) {
                        pages.set_source_buffer(Some(buffer_id));
                    }
                    if let Some(key) = self.stack.hidden.remove(&id) {
                        self.move_document_view(buffer_id, key, view);
                    } else if let Some(position) = position {
                        if self.documents.contains(buffer_id) {
                            self.documents
                                .restore_deferred_view(buffer_id, view, position)?;
                        } else {
                            self.positions.insert((buffer_id, view), position);
                        }
                    }
                }
                _ => {}
            }
        }
        self.sync_git_stack();
        Ok(())
    }

    pub(super) fn record_page_split(&mut self, view: u64) {
        if let Some(pages) = self.pane_pages(view) {
            for position in pages.stack_positions() {
                self.stack
                    .push(view, LayerContent::Page(Box::new(position)));
            }
        }
    }
    pub(super) fn split_manager(&mut self, view: u64, manager: Manager) {
        let id = self
            .stack
            .push(view, LayerContent::Manager(manager.position.clone()));
        self.stack.managers.insert(id, manager);
    }
    pub(super) fn split_git_layer(&mut self, source: u64, target: u64) {
        let mut layer = self.stack.layers[&source]
            .last()
            .expect("a Git layer is visible in the source pane")
            .clone();
        self.capture_git_layer(&mut layer, true);
        if let LayerContent::GitSidebar { target, .. } = &mut layer.content {
            *target = None;
        }
        self.stack.push(target, layer.content);
        self.sync_git_stack();
    }

    pub(super) fn push_stack_diff(&mut self, view: u64) -> u64 {
        self.capture_stacks();

        if let Some(pages) = self.pages_mut(view) {
            pages.suspend();
        }
        let id = self.stack.push(
            view,
            LayerContent::ProjectDiff {
                buffer_ids: Vec::new(),
                position: ProjectPosition::default(),
            },
        );
        self.unmount_documents();
        id
    }

    pub(super) fn push_stack_sidebar(&mut self, side: Direction) -> u64 {
        let view = self.active_pane().unwrap().view_id;
        let target = self
            .stack
            .layers
            .get(&view)
            .and_then(|l| l.last())
            .filter(|l| matches!(l.content, LayerContent::ProjectDiff { .. }))
            .map(|l| l.id);
        let new = self.split_stack(view, side);
        self.stack.push(
            new,
            LayerContent::GitSidebar {
                target,
                position: SidebarPosition::default(),
            },
        )
    }
    pub(super) fn close_stack_sidebar(&mut self, id: u64) {
        if let Some(view) = self.stack_layer_view(id) {
            self.capture_stacks();
            self.stack.remove(&[id]);
            if self.stack.layers[&view].is_empty() {
                self.close_pane(view);
            } else {
                self.project_stacks()
                    .expect("revealing the layer beneath the sidebar restores a valid view");
            }
            self.sync_git_stack();
        }
    }
    pub(super) fn reveal_stack_layer(&mut self, id: u64, split: Option<Direction>) -> Result<()> {
        let source = self
            .stack_layer_view(id)
            .context("the target layer was closed")?;
        if split.is_none() && self.stack_top(source) == Some(id) {
            return Ok(());
        }
        self.capture_stacks();
        let target = split.map_or(source, |side| self.split_stack(source, side));
        let layers = self.stack.remove(&[id]);
        self.stack.layers.get_mut(&target).unwrap().extend(layers);
        self.project_stacks()
    }
}
