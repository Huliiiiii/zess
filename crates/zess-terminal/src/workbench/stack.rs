use super::*;
use close::Removal;
use history::History;
use manager::Manager;
use zess_protocol::workspace_view::{Layer, LayerContent, layout::SplitRatio};
mod close;
mod commands;
mod editor;
pub(super) use editor::EditorLayer;
mod excerpts;
mod history;
mod jumps;
pub(super) use jumps::CursorNavigation;
pub(super) mod manager;
mod placement;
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
    editors: BTreeMap<u64, EditorLayer>,
    managers: BTreeMap<u64, Manager>,
    pub(super) excerpts: BTreeMap<u64, super::excerpts::ExcerptView>,
    registers: BTreeMap<char, Vec<LayerContent>>,
    choosing_register: bool,
    register: Option<char>,
    history: History,
    jumps: BTreeMap<u64, jumps::JumpHistory>,
    replay: Option<jumps::Replay>,
    saving: Option<save::PendingSave>,
}

// Inline drafts render over their source. Input and navigation still belong to
// the top layer, while the underlying page keeps its subscription and viewport.
pub(super) fn visible_layer(layers: &[Layer]) -> Option<&Layer> {
    layers
        .iter()
        .rev()
        .find(|layer| !matches!(layer.content, LayerContent::Draft { .. }))
}

// A full-screen document has its own view binding. Keep the underlying
// document mounted when the editor covers it, including pending comparisons.
pub(super) fn mounted_layer(layers: &[Layer]) -> Option<&Layer> {
    layers.iter().rev().find(|layer| {
        !matches!(
            layer.content,
            LayerContent::Draft { .. } | LayerContent::PageDocument { .. }
        )
    })
}

impl StackState {
    const fn layer(&mut self, content: LayerContent) -> Layer {
        self.next_id += 1;
        Layer {
            id: self.next_id,
            temporary: false,
            content,
        }
    }

    pub(super) fn push(&mut self, view: u64, content: LayerContent) -> u64 {
        let layer = self.layer(content);
        let id = layer.id;
        self.layers.entry(view).or_default().push(layer);
        id
    }

    pub(super) fn remove(&mut self, ids: &[u64]) -> Vec<Layer> {
        self.layers
            .values_mut()
            .flat_map(|layers| layers.extract_if(.., |l| ids.contains(&l.id)))
            .collect()
    }

    fn restore_contents(
        &mut self,
        saved: &WorkspaceView,
        state: &SessionSnapshot,
        mut draft: Option<(u64, Box<Draft>)>,
    ) -> BTreeSet<u64> {
        self.next_id = self.next_id.max(saved.layer_watermark);
        self.layers.clone_from(&saved.stacks);
        self.editors.clear();
        let mut diffs = BTreeSet::new();
        let mut document = Workbench::restored_page_document(saved, state);
        for (&view, layers) in &mut self.layers {
            layers.retain(|layer| {
                self.next_id = self.next_id.max(layer.id);
                match &layer.content {
                    LayerContent::PageDocument { .. } => {
                        let Some((_, pane)) =
                            document.take_if(|(id, pane)| *id == layer.id && pane.view_id == view)
                        else {
                            return false;
                        };
                        self.editors
                            .insert(layer.id, EditorLayer::Document(DocumentEditor::Page(pane)));
                        true
                    }
                    LayerContent::Draft { .. } => {
                        let Some((_, draft)) = draft.take_if(|(id, _)| *id == layer.id) else {
                            return false;
                        };
                        self.editors.insert(layer.id, EditorLayer::Draft(draft));
                        true
                    }
                    LayerContent::ProjectDiff { .. } => {
                        diffs.insert(layer.id);
                        true
                    }
                    LayerContent::Document { buffer_id, .. } => is_document(state, *buffer_id),
                    LayerContent::ProjectEdits { .. } | LayerContent::Results { .. } => layer
                        .content
                        .document_ids()
                        .all(|&id| is_document(state, id)),
                    _ => true,
                }
            });
        }

        if let Some((_, draft)) = draft {
            let view = saved
                .text_panes
                .as_ref()
                .map_or(0, |panes| panes.active().view_id);
            self.push_editor(view, EditorLayer::Draft(draft));
        }
        diffs
    }

    pub(super) fn is_initial_document(&self, view: u64) -> bool {
        self.history.is_empty()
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

    pub(super) fn protect_editors(&self, mut selected: impl FnMut(u64, u64) -> bool) -> Result<()> {
        if self.editors.is_empty() {
            return Ok(());
        }
        ensure!(
            !self
                .layers
                .iter()
                .any(|(&view, layers)| layers.iter().any(|layer| {
                    self.editors.contains_key(&layer.id) && selected(view, layer.id)
                        || layer
                            .content
                            .editor_source()
                            .is_some_and(|id| selected(view, id))
                })),
            "Resume the editor with Ctrl-I before moving or closing its source."
        );
        Ok(())
    }

    pub(super) fn forget(&mut self, view: u64) {
        if let Some(layers) = self.layers.remove(&view) {
            for layer in &layers {
                self.editors.remove(&layer.id);
            }
            self.history
                .forget_layers(&layers.iter().map(|l| l.id).collect::<Vec<_>>());
        }
        self.jumps.remove(&view);
        self.mounted.remove(&view);
    }
}

impl Workbench {
    pub(super) fn stack_manager(&self, view: u64) -> Option<&Manager> {
        let PaneSurface::Manager(id) = self.pane_surface(view) else {
            return None;
        };
        self.stack.managers.get(&id)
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
    pub(super) fn pane_pages(&self, view: u64) -> Option<&Pages> {
        if self.active_pane()?.view_id == view {
            Some(&self.pages)
        } else {
            self.other_pages.get(&view)
        }
    }
    pub(crate) fn stack_documents(&self) -> BTreeSet<u64> {
        let mut documents = BTreeSet::new();
        if let Some(editor) = self.stored_document_editor() {
            documents.insert(editor.pane().buffer_id);
        }
        for pane in self.panes.iter().flat_map(DocumentPanes::panes) {
            let Some(layers) = self.stack.layers.get(&pane.view_id) else {
                documents.insert(pane.buffer_id);
                continue;
            };
            for layer in layers {
                self.collect_layer_documents(layer, &mut documents);
            }
        }
        documents
    }

    fn collect_layer_documents(&self, layer: &Layer, documents: &mut BTreeSet<u64>) {
        documents.extend(layer.content.document_ids());
        if matches!(layer.content, LayerContent::ProjectDiff { .. }) {
            self.extend_git_save_targets(documents);
        }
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
        self.stack.history.forget_layers(&removed);
        if pages.is_empty()
            && self.stack.layers[&view].is_empty()
            && let Some(layout) = &self.panes
            && layout.panes().len() > 1
        {
            let pane = self.closed_pane(layout.pane_position(view));
            self.stack.history.remember_closed_pane(pane);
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
        let top = mounted_layer(layers).map(|layer| layer.id);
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
                        && let Some(state) =
                            self.documents.view_state(*buffer_id, key).or_else(|| {
                                self.positions
                                    .get(&(*buffer_id, key))
                                    .map(|position| position.state.clone())
                            })
                    {
                        *position = Some(state);
                    }
                }
                LayerContent::ProjectEdits { .. } | LayerContent::Results { .. } => {
                    if let Some(edits) = self.stack.excerpts.get(&layer.id) {
                        layer.content = edits.content(&self.documents);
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

    pub(super) fn snapshot_stacks(&self, saved: &mut WorkspaceView) {
        saved.stacks.clone_from(&self.stack.layers);
        for pane in saved.text_panes.iter().flat_map(DocumentPanes::panes) {
            let view = pane.view_id;
            saved.stacks.entry(view).or_insert_with(|| {
                saved.layer_watermark += 1;
                vec![Layer {
                    id: saved.layer_watermark,
                    temporary: false,
                    content: LayerContent::Document {
                        buffer_id: pane.buffer_id,
                        position: None,
                    },
                }]
            });
        }

        for (&view, layers) in &mut saved.stacks {
            self.capture_layers(view, layers);
        }

        let active = self.active_pane().map_or(0, |pane| pane.view_id);
        for (&view_id, pages) in self.other_pages.iter().chain([(&active, &self.pages)]) {
            let workspace = pages.snapshot();
            saved.modified_models.extend(workspace.modified_models);
            if !workspace.cached.is_empty() || !workspace.inactive_tabs.is_empty() {
                saved.pages.push(PanePages {
                    view_id,
                    cached: workspace.cached,
                    inactive_tabs: workspace.inactive_tabs,
                });
            }

            if pages.navigated()
                && let Some(layers) = saved.stacks.get_mut(&view_id)
            {
                layers.retain(|layer| match &layer.content {
                    LayerContent::Page(page) => {
                        workspace.stack.iter().any(|p| p.page_id == page.page_id)
                    }
                    _ => true,
                });
            }
            for page in workspace.stack {
                let layers = saved.stacks.entry(view_id).or_default();
                if let Some(layer) = layers.iter_mut().find(|layer| {
                    matches!(&layer.content, LayerContent::Page(previous) if previous.page_id == page.page_id)
                }) {
                    layer.content = LayerContent::Page(Box::new(page));
                } else {
                    saved.layer_watermark += 1;
                    layers.push(Layer { id: saved.layer_watermark, temporary: false, content: LayerContent::Page(Box::new(page)) });
                }
            }
        }
        saved.pages.sort_unstable_by_key(|pane| pane.view_id);
    }

    pub(super) fn restore_stacks(
        &mut self,
        saved: &WorkspaceView,
        state: &SessionSnapshot,
    ) -> Result<()> {
        for edits in std::mem::take(&mut self.stack.excerpts).into_values() {
            self.documents.remove_view(edits.view_id);
        }
        for (_, key) in std::mem::take(&mut self.stack.hidden) {
            self.documents.remove_view(key);
            self.positions.retain(|(_, view), _| *view != key);
        }
        self.stack.jumps.clear();
        self.stack.history = History::default();
        self.stack.mounted.clear();
        self.stack.managers.clear();
        let draft = saved
            .draft
            .as_ref()
            .map(|draft| self.restore_draft(draft))
            .transpose()?;
        let diffs = self.stack.restore_contents(saved, state, draft);
        if let Some((_, editor)) = self.stack.document_editor() {
            let pane = editor.pane();
            self.documents.open(pane.buffer_id);
            if let Some(position) = &saved.page_document_position {
                self.positions
                    .insert((pane.buffer_id, pane.view_id), position.clone().into());
            }
        }
        if let Some(panes) = saved.text_panes.clone() {
            self.restore_panes(panes, saved, state);
        }

        for buffer_id in saved.stack_documents().filter(|&id| is_document(state, id)) {
            self.documents.open(buffer_id);
        }
        for (&view, layers) in &mut self.stack.layers {
            let top = mounted_layer(layers).map(|layer| layer.id);
            for layer in layers {
                match &mut layer.content {
                    LayerContent::Document {
                        buffer_id,
                        position,
                    } => {
                        let key = if Some(layer.id) == top {
                            self.stack.mounted.insert(view, (layer.id, *buffer_id));
                            view
                        } else {
                            let Some(panes) = &mut self.panes else {
                                continue;
                            };
                            let key = panes.allocate_view();
                            self.stack.hidden.insert(layer.id, key);
                            key
                        };
                        if let Some(position) = position {
                            self.positions
                                .insert((*buffer_id, key), position.clone().into());
                        }
                    }
                    LayerContent::Manager(position) => {
                        self.stack
                            .managers
                            .insert(layer.id, Manager::restore(position.clone()));
                    }
                    LayerContent::GitSidebar { target, .. } => {
                        *target = target.filter(|id| diffs.contains(id));
                    }
                    _ => {}
                }
            }
        }
        self.stack.reconcile_managers();
        self.restore_excerpts()
    }

    fn restore_panes(
        &mut self,
        mut panes: DocumentPanes,
        saved: &WorkspaceView,
        state: &SessionSnapshot,
    ) {
        for pane in panes.panes() {
            let view = pane.view_id;
            let layers = self.stack.layers.get(&view);
            if layers.is_some_and(Vec::is_empty)
                && self
                    .stack
                    .document_editor()
                    .is_none_or(|(_, editor)| editor.pane().view_id != view)
            {
                self.stack.layers.remove(&view);
                if panes.close(view) {
                    continue;
                }
            }
            let buffer = self.stack.layers.get(&view).and_then(|layers| {
                layers.iter().rev().find_map(|layer| match &layer.content {
                    LayerContent::Document { buffer_id, .. } => Some(*buffer_id),
                    _ => None,
                })
            });
            let previous = saved
                .page_document
                .filter(|layer| layer.previous.view_id == view)
                .map_or(pane.buffer_id, |layer| layer.previous.buffer_id);
            let binding = buffer.unwrap_or(previous);
            if is_document(state, binding) {
                panes.set_buffer(view, binding);
            } else if let Some(current) =
                state.workspace.current.filter(|&id| is_document(state, id))
            {
                panes.set_buffer(view, current);
            }
        }
        let restored = panes.panes();
        if restored
            .iter()
            .all(|pane| is_document(state, pane.buffer_id))
        {
            let previous = self.panes.replace(panes);
            for pane in previous.iter().flat_map(DocumentPanes::panes) {
                if !restored.iter().any(|other| other.view_id == pane.view_id) {
                    self.remove_pane_view(pane.view_id);
                }
            }
            for pane in restored {
                self.documents.open(pane.buffer_id);
            }
        }
    }

    pub(super) fn keep_edited_document(&mut self, pane: DocumentPane) {
        if let Some(layer) = self
            .stack
            .layers
            .get_mut(&pane.view_id)
            .and_then(|layers| layers.last_mut())
            && matches!(layer.content, LayerContent::Document {buffer_id,..} if buffer_id == pane.buffer_id)
        {
            layer.temporary = false;
        }
    }

    pub(super) fn visit_document(&mut self, view: u64, buffer_id: u64) {
        if let Some(pane) = self
            .panes
            .as_ref()
            .and_then(|p| p.panes().into_iter().find(|p| p.view_id == view))
        {
            self.capture_stack(pane);
            if let Some(layer) = self.stack.layers[&view].iter().rev().find(|layer| {
                layer.temporary && matches!(layer.content, LayerContent::Document { buffer_id: id, .. } if id == buffer_id)
            }) {
                let id = layer.id;
                self.keep_layer(id);
                self.reveal_stack_layer(id).expect("the temporary layer is live and has a valid view");
                return;
            }
            let id = self.push_layer(
                view,
                LayerContent::Document {
                    buffer_id,
                    position: None,
                },
            );
            self.stack.mounted.insert(view, (id, buffer_id));
            self.sync_git_stack();
        }
    }

    pub(super) fn split_stack(&mut self, view: u64, side: Direction, ratio: SplitRatio) -> u64 {
        let panes = self.panes.as_mut().unwrap();
        let previous = panes.active().view_id;
        let (_, target) = panes.split_at_with_ratio(view, side, ratio);
        self.pane_zoomed = false;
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
            if self
                .stack
                .layers
                .get(&view)
                .and_then(|layers| mounted_layer(layers))
                .is_some_and(|layer| layer.id == id)
            {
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
        self.stack.excerpts.retain(|id, edits| {
            if live.contains(id) {
                return true;
            }
            self.documents.remove_view(edits.view_id);
            false
        });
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
            for layer in layers
                .iter()
                .rev()
                .skip_while(|layer| {
                    matches!(
                        layer.content,
                        LayerContent::Draft { .. } | LayerContent::PageDocument { .. }
                    )
                })
                .skip(1)
            {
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
                        self.positions
                            .insert((*buffer_id, key), position.clone().into());
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn project_stacks(&mut self) -> Result<()> {
        self.restore_hidden_views()?;
        self.restore_excerpts()?;
        let mut resources = crate::pages::PageResources::default();
        let panes = self.panes.as_ref().unwrap().panes();
        let visible: BTreeSet<_> = self
            .stack
            .layers
            .values()
            .filter_map(|layers| match &visible_layer(layers)?.content {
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
            let top = mounted_layer(layers).cloned();
            let suspended = !matches!(
                visible_layer(layers).map(|l| &l.content),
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
                    ..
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
                    ..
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
                            self.positions.insert((buffer_id, view), position.into());
                        }
                    }
                }
                _ => {}
            }
        }
        self.sync_git_stack();
        self.stack.reconcile_managers();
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

    pub(super) fn push_layer(&mut self, view: u64, content: LayerContent) -> u64 {
        if let Some(pages) = self.pages_mut(view)
            && !pages.is_empty()
        {
            pages.suspend();
        }
        let id = self.stack.push(view, content);
        self.unmount_documents();
        id
    }
}
