use super::*;
use manager::{Manager, Row};
use zess_protocol::workspace_view::{Layer, LayerContent, ProjectPosition, SidebarPosition};
mod commands;
pub(super) mod manager;
mod save;

type Stacks = BTreeMap<u64, Vec<Layer>>;

struct Edit {
    layout: DocumentPanes,
    layers: Stacks,
}

#[derive(Default)]
pub(super) struct StackState {
    pub(super) layers: Stacks,
    next_id: u64,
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

    fn push(&mut self, view: u64, content: LayerContent) -> u64 {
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

    pub(super) fn forget(&mut self, view: u64) {
        self.layers.remove(&view);
        self.managers.remove(&view);
    }
}

fn direction(name: &str) -> Option<Direction> {
    match name {
        "left" => Some(Direction::Left),
        "right" => Some(Direction::Right),
        "up" => Some(Direction::Up),
        "down" => Some(Direction::Down),
        _ => None,
    }
}

impl Workbench {
    pub(super) fn stack_manager(&self, view: u64) -> Option<&Manager> {
        self.stack.managers.get(&view)
    }
    pub(super) fn stack_manager_mut(&mut self, view: u64) -> Option<&mut Manager> {
        self.stack.managers.get_mut(&view)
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
    pub(super) fn stack_rows(&self, target: u64, state: &SessionSnapshot) -> Option<Vec<Row>> {
        let layers = self.stack.layers.get(&target)?;
        let mut rows = Vec::with_capacity(layers.len());
        let mut paths = BTreeMap::new();
        for layer in layers.iter().rev() {
            let (title, modified) = match &layer.content {
                LayerContent::Document { buffer_id, .. } => {
                    let buffer = state.buffers.iter().find(|b| b.id == *buffer_id);
                    let path = buffer.and_then(|b| match &b.kind {
                        BufferKind::Text { path } => path.as_deref(),
                        _ => None,
                    });
                    let name = path
                        .and_then(|p| std::path::Path::new(p).file_name()?.to_str())
                        .unwrap_or("[scratch]");
                    if let Some(path) = path {
                        paths
                            .entry(name)
                            .or_insert_with(BTreeMap::new)
                            .insert(layer.id, path);
                    }
                    (
                        name.to_owned(),
                        self.documents
                            .modified(*buffer_id)
                            .unwrap_or_else(|| buffer.is_some_and(|b| b.modified)),
                    )
                }
                LayerContent::Manager(_) => ("Stack Manager".into(), false),
                LayerContent::Page(page) => {
                    let (title, _, modified) = self
                        .pane_pages(target)
                        .unwrap_or(&self.pages)
                        .stack_page_info(page);
                    (title, modified)
                }
                LayerContent::ProjectDiff { buffer_ids, .. } => (
                    "Project Diff".into(),
                    buffer_ids
                        .iter()
                        .any(|&id| self.documents.modified(id) == Some(true)),
                ),
                LayerContent::GitSidebar { .. } => ("Git".into(), false),
            };
            rows.push(Row {
                id: layer.id,
                title,
                modified,
            });
        }
        paths.retain(|_, group| {
            let mut values = group.values();
            let first = values.next();
            values.any(|path| Some(path) != first)
        });
        for row in &mut rows {
            if let Some(group) = paths.get(row.title.as_str())
                && let Some(path) = group.get(&row.id)
            {
                row.title = std::path::Path::new(path)
                    .strip_prefix(&state.workspace_root)
                    .ok()
                    .and_then(|p| p.to_str())
                    .unwrap_or(path)
                    .to_owned();
            }
        }
        Some(rows)
    }

    // The visible text and item views own the live cursor until the next structural edit.
    fn capture_stack(&mut self, pane: DocumentPane) {
        let DocumentPane {
            view_id: view,
            buffer_id,
        } = pane;
        let pages = self.pane_pages(view).map_or_default(Pages::stack_positions);
        let mut layers = self.stack.layers.remove(&view).unwrap_or_default();
        if layers.is_empty() {
            layers.push(self.stack.layer(LayerContent::Document {
                buffer_id,
                position: None,
            }));
        }
        if let Some(Layer {
            content:
                LayerContent::Document {
                    buffer_id: id,
                    position,
                },
            ..
        }) = layers.last_mut()
            && *id == buffer_id
        {
            *position = self
                .documents
                .view_state(buffer_id, view)
                .or_else(|| self.positions.get(&(buffer_id, view)).cloned())
                .or_else(|| position.take());
        }
        if let Some(Layer {
            content: LayerContent::Manager(position),
            ..
        }) = layers.last_mut()
            && let Some(manager) = self.stack_manager(view)
        {
            position.clone_from(&manager.position);
        }
        let top = layers.last().map(|layer| layer.id);
        for layer in &mut layers {
            self.capture_git_layer(layer, Some(layer.id) == top);
        }
        layers.retain(|layer| match &layer.content {
            LayerContent::Page(position) => {
                pages.iter().any(|next| next.page_id == position.page_id)
            }
            _ => true,
        });
        for page in pages {
            if let Some(old) = layers
                .iter_mut()
                .find(|l| matches!(&l.content,LayerContent::Page(p) if p.page_id==page.page_id))
            {
                old.content = LayerContent::Page(Box::new(page));
            } else {
                layers.push(self.stack.layer(LayerContent::Page(Box::new(page))));
            }
        }
        self.stack.layers.insert(view, layers);
    }

    pub(super) fn sync_stack_pages(&mut self) -> Result<()> {
        let Some(layout) = &self.panes else {
            return Ok(());
        };
        let mut reveal = false;
        for pane in layout.panes() {
            let view = pane.view_id;
            let current = self
                .pane_pages(view)
                .and_then(|pages| pages.scope().and_then(|_| pages.active_page_id()));
            let previous = self
                .stack
                .layers
                .get(&view)
                .and_then(|layers| layers.last())
                .and_then(|layer| match &layer.content {
                    LayerContent::Page(p) => Some(p.page_id),
                    _ => None,
                });
            if current != previous && self.page_document.is_none() {
                reveal = true;
                break;
            }
        }
        if reveal {
            self.capture_stacks();
            self.project_stacks()?;
        }
        Ok(())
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
            for layer in &mut *layers {
                self.capture_git_layer(layer, self.stack_top(view) == Some(layer.id));
            }
            if let Some(manager) = self.stack_manager(view)
                && let Some(layer) = layers.last_mut()
            {
                layer.content = LayerContent::Manager(manager.position.clone());
            }
            if let Some(Layer {
                content:
                    LayerContent::Document {
                        buffer_id,
                        position,
                    },
                ..
            }) = layers.last_mut()
                && let Some(state) = self.documents.view_state(*buffer_id, view)
            {
                *position = Some(state);
            }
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
        for (&view, layers) in stacks {
            if let Some(Layer {
                content: LayerContent::Manager(position),
                ..
            }) = layers.last()
            {
                self.stack
                    .managers
                    .insert(view, Manager::restore(position.clone()));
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
            self.stack.push(
                view,
                LayerContent::Document {
                    buffer_id,
                    position: None,
                },
            );
            self.stack.managers.remove(&view);
            if let Some(pages) = self.pages_mut(view)
                && !pages.is_empty()
            {
                pages.suspend();
            }
            self.sync_git_stack();
        }
    }

    fn remember_edit(&mut self) {
        self.stack.undo.push(Edit {
            layout: self.panes.clone().unwrap(),
            layers: self.stack.layers.clone(),
        });
    }

    fn split_stack(&mut self, view: u64, side: Direction) -> u64 {
        let panes = self.panes.as_mut().unwrap();
        let previous = panes.active().view_id;
        let (_, target) = panes.split_at(view, side);
        self.set_page_focus(previous);
        self.stack.layers.insert(target.view_id, vec![]);
        target.view_id
    }

    fn project_stacks(&mut self) -> Result<()> {
        let panes = self.panes.as_ref().unwrap().panes();
        for pane in &panes {
            let view = pane.view_id;
            let visible = self
                .stack
                .layers
                .get(&view)
                .and_then(|s| s.last())
                .and_then(|l| match &l.content {
                    LayerContent::Page(p) => Some(p.page_id),
                    _ => None,
                });
            if let Some(pages) = self.pages_mut(view)
                && pages.active_page_id().is_some()
                && pages.active_page_id() != visible
            {
                pages.suspend();
            }
        }
        self.stack.managers.clear();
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
            let top = layers.last().map(|l| l.content.clone());
            let suspended = !matches!(top, Some(LayerContent::Page(_)));
            if let Some(pages) = self.pages_mut(view) {
                pages.set_stack_positions(positions, suspended);
            }
            match top {
                None => {
                    self.close_pane(view);
                }
                Some(LayerContent::Manager(position)) => {
                    self.stack.managers.insert(view, Manager::restore(position));
                }
                Some(LayerContent::Document {
                    buffer_id,
                    position,
                }) => {
                    self.panes.as_mut().unwrap().set_buffer(view, buffer_id);
                    self.documents.open(buffer_id);
                    if let Some(pages) = self.pages_mut(view) {
                        pages.set_source_buffer(Some(buffer_id));
                    }
                    if let Some(position) = position {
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
        self.stack
            .push(view, LayerContent::Manager(manager.position.clone()));
        self.stack.managers.insert(view, manager);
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
        self.stack.managers.remove(&view);
        if let Some(pages) = self.pages_mut(view) {
            pages.suspend();
        }
        self.stack.push(
            view,
            LayerContent::ProjectDiff {
                buffer_ids: Vec::new(),
                position: ProjectPosition::default(),
            },
        )
    }

    pub(super) fn push_stack_sidebar(&mut self, side: &str) -> u64 {
        let view = self.active_pane().unwrap().view_id;
        let target = self
            .stack
            .layers
            .get(&view)
            .and_then(|l| l.last())
            .filter(|l| matches!(l.content, LayerContent::ProjectDiff { .. }))
            .map(|l| l.id);
        let new = self.split_stack(view, direction(side).unwrap_or(Direction::Left));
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
    pub(super) fn reveal_stack_layer(&mut self, id: u64, split: Option<&str>) -> Result<()> {
        let source = self
            .stack_layer_view(id)
            .context("the target layer was closed")?;
        if split.is_none() && self.stack_top(source) == Some(id) {
            return Ok(());
        }
        self.capture_stacks();
        let target = split
            .and_then(direction)
            .map_or(source, |side| self.split_stack(source, side));
        let layers = self.stack.remove(&[id]);
        self.stack.layers.get_mut(&target).unwrap().extend(layers);
        self.project_stacks()
    }
}
