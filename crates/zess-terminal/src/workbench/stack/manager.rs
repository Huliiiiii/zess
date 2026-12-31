use std::collections::{HashMap, HashSet};
use std::path::Path;

use zess_plugin::{ItemSelection, ModeId, PreviewArea, RowRange};
use zess_protocol::{
    BufferKind, SessionSnapshot,
    workspace_view::{Layer, LayerContent, ManagerPosition},
};
use zess_ui::{
    CursorShape, DisplayRow, Frame, FrameRow, ItemJump, JumpInput, MouseEvent, MouseKind, RowStyle,
    ScrollMode, fit, item_label, scroll_limit_with_margin, scroll_with_margin,
};

use super::StackState;
use crate::items::{ItemChange, Items, Rows};
use crate::workbench::{EditorLayer, Workbench, presentation::span};

pub(in crate::workbench) struct Row {
    id: u64,
    pub title: String,
    modified: bool,
}

impl StackState {
    pub(in crate::workbench) fn manager_rows(
        &mut self,
        host: u64,
    ) -> Option<(&mut Manager, &[Layer])> {
        let manager = self.managers.get_mut(&self.layers.get(&host)?.last()?.id)?;
        let layers = self.layers.get(&manager.position.target)?;
        manager.reconcile(layers);
        Some((manager, layers))
    }
}

impl Workbench {
    pub(in crate::workbench) fn stack_rows<'a>(
        &'a self,
        target: u64,
        state: &'a SessionSnapshot,
    ) -> Option<impl ExactSizeIterator<Item = Row> + 'a> {
        let layers = self.stack.layers.get(&target)?;
        let mut paths = HashMap::new();
        let mut names = HashMap::new();
        for layer in layers {
            let LayerContent::Document { buffer_id, .. } = &layer.content else {
                continue;
            };
            if paths.contains_key(buffer_id) {
                continue;
            }
            let Some(buffer) = state.buffers.iter().find(|b| b.id == *buffer_id) else {
                continue;
            };
            let path = match &buffer.kind {
                BufferKind::Text { path } => path.as_deref(),
                BufferKind::Snapshot {
                    title: Some(title), ..
                } => {
                    paths.insert(*buffer_id, (title.as_str(), None));
                    continue;
                }
                _ => None,
            };
            let name = path
                .and_then(|p| Path::new(p).file_name()?.to_str())
                .unwrap_or("[scratch]");
            if let Some(path) = path {
                let unique = names.entry(name).or_insert(Some(path));
                if *unique != Some(path) {
                    *unique = None;
                }
            }
            paths.insert(*buffer_id, (name, path));
        }

        Some(layers.iter().rev().map(move |layer| {
            let (title, modified) = match &layer.content {
                LayerContent::Document { buffer_id, .. } => {
                    let (name, path) = paths.get(buffer_id).copied().unwrap_or(("[scratch]", None));
                    let title = if let Some(path) = path
                        && names[name].is_none()
                    {
                        Path::new(path)
                            .strip_prefix(&state.workspace_root)
                            .ok()
                            .and_then(|p| p.to_str())
                            .unwrap_or(path)
                    } else {
                        name
                    };
                    (
                        title.to_owned(),
                        self.documents.is_modified(*buffer_id, state),
                    )
                }
                LayerContent::PageDocument { .. } => {
                    let Some(EditorLayer::Document(doc)) = self.stack.editors.get(&layer.id) else {
                        unreachable!("the document belongs to a live editor");
                    };
                    let buffer = doc.pane().buffer_id;
                    let title = self
                        .documents
                        .text(buffer)
                        .and_then(zess_text::TextBuffer::path)
                        .map_or_else(
                            || "Temporary document".into(),
                            |path| path.display().to_string(),
                        );
                    (title, self.documents.is_modified(buffer, state))
                }
                LayerContent::Draft { .. } => ("Draft".into(), true),
                LayerContent::Manager(_) => ("Stack Manager".into(), false),
                LayerContent::Page(page) => {
                    let (title, _, modified) = self
                        .pane_pages(target)
                        .unwrap_or(&self.pages)
                        .stack_page_info(page);
                    (title, modified)
                }
                LayerContent::ProjectEdits { .. } | LayerContent::Results { .. } => (
                    self.stack.excerpts[&layer.id].title().to_owned(),
                    layer
                        .content
                        .document_ids()
                        .any(|&id| self.documents.is_modified(id, state)),
                ),
                LayerContent::ProjectDiff { buffer_ids, .. } => (
                    "Project Diff".into(),
                    buffer_ids
                        .iter()
                        .any(|&id| self.documents.is_modified(id, state)),
                ),
                LayerContent::GitSidebar { .. } => ("Git".into(), false),
            };
            Row {
                id: layer.id,
                title,
                modified,
            }
        }))
    }
}

pub(in crate::workbench) struct Manager {
    pub position: ManagerPosition,
    height: usize,
    scroll_mode: ScrollMode,
    jump: Option<ItemJump>,
}

impl Manager {
    pub fn new(target: u64) -> Self {
        Self::restore(ManagerPosition {
            target,
            selection: ItemSelection::default(),
            scroll: 0,
            selecting: false,
        })
    }

    pub const fn restore(position: ManagerPosition) -> Self {
        Self {
            position,
            height: 0,
            scroll_mode: ScrollMode::UserControlled,
            jump: None,
        }
    }

    pub const fn mode(&self) -> ModeId {
        if self.position.selecting {
            ModeId::SELECT
        } else {
            ModeId::NORMAL
        }
    }

    pub(super) fn selected(&self, layers: &[Layer], range: RowRange) -> Vec<u64> {
        let rows = layers.iter().rev().map(|layer| layer.id);
        let ids = self
            .position
            .selection
            .selected
            .iter()
            .filter_map(|id| id.parse::<u64>().ok())
            .collect::<HashSet<_>>();
        match range {
            RowRange::All => rows.collect(),
            RowRange::Selection => rows.filter(|id| ids.contains(id)).collect(),
            RowRange::BeforeSelection => {
                let end = rows.clone().position(|id| ids.contains(&id)).unwrap_or(0);
                rows.take(end).collect()
            }
            RowRange::AfterSelection => {
                let start = rows
                    .clone()
                    .rposition(|id| ids.contains(&id))
                    .map_or(layers.len(), |index| index + 1);
                rows.skip(start).collect()
            }
        }
    }

    pub(super) fn select_range(&mut self, layers: &[Layer], range: RowRange) {
        match range {
            RowRange::Selection => {}
            RowRange::All => {
                self.navigate("data.select-all", 1, layers);
            }
            RowRange::BeforeSelection | RowRange::AfterSelection => {
                let ids = self.selected(layers, range);
                if !ids.is_empty() {
                    self.select(&ids);
                }
            }
        }
    }

    pub fn select(&mut self, ids: &[u64]) {
        let primary = ids.first().map(u64::to_string);
        self.position.selection = ItemSelection {
            selected: ids.iter().map(u64::to_string).collect(),
            anchor: primary.clone(),
            primary,
        };
        self.position.selecting = false;
        self.scroll_mode = ScrollMode::FollowSelection;
    }

    fn reconcile(&mut self, layers: &[Layer]) {
        let selection = &mut self.position.selection;
        if selection.selected.is_empty() {
            return;
        }

        let rows = Rows::Stack(layers);
        let primary = rows.position(selection.primary.as_deref());
        let single = primary.is_some()
            && selection.selected.as_slice() == selection.primary.as_slice()
            && selection.anchor == selection.primary;
        if single {
            return;
        }

        let ids = layers.iter().map(|layer| layer.id).collect::<HashSet<_>>();
        selection
            .selected
            .retain(|id| id.parse().is_ok_and(|id: u64| ids.contains(&id)));
        if primary.is_none() {
            selection.primary = selection
                .selected
                .first()
                .cloned()
                .or_else(|| layers.last().map(|layer| layer.id.to_string()));
            if selection.selected.is_empty() {
                selection.selected.extend(selection.primary.iter().cloned());
                self.position.selecting = false;
            }
            self.scroll_mode = ScrollMode::FollowSelection;
        }
        if rows.position(selection.anchor.as_deref()).is_none() {
            selection.anchor.clone_from(&selection.primary);
        }
    }

    pub(in crate::workbench) fn viewport(&mut self, layers: &[Layer], height: usize) {
        self.height = height;
        let primary = Rows::Stack(layers)
            .position(self.position.selection.primary.as_deref())
            .unwrap_or(0);
        self.position.scroll = match self.scroll_mode {
            ScrollMode::FollowSelection => {
                scroll_with_margin(self.position.scroll, primary, height, 5)
            }
            ScrollMode::UserControlled => {
                self.position
                    .scroll
                    .min(scroll_limit_with_margin(layers.len(), height, 5))
            }
        };
    }

    const fn items<'a>(&'a mut self, layers: &'a [Layer]) -> Items<'a> {
        Items {
            rows: Rows::Stack(layers),
            selection: &mut self.position.selection,
            selecting: self.position.selecting,
            scroll: &mut self.position.scroll,
            height: self.height,
        }
    }

    pub fn feed_key(&mut self, key: &str, layers: &[Layer]) -> bool {
        let Some(jump) = self.jump.take() else {
            return false;
        };
        match jump.input(key) {
            JumpInput::Waiting(labels) => self.jump = Some(labels),
            JumpInput::Cancelled => {}
            JumpInput::Selected(id) => {
                if let Some(target) = Rows::Stack(layers).position(Some(&id)) {
                    self.items(layers).choose(target, false);
                    self.scroll_mode = ScrollMode::FollowSelection;
                }
            }
        }
        true
    }

    pub(super) fn navigate(&mut self, name: &str, count: usize, layers: &[Layer]) -> bool {
        if name == "data.goto-word" {
            let visible = layers
                .iter()
                .rev()
                .skip(self.position.scroll)
                .take(self.height)
                .map(|layer| layer.id.to_string())
                .collect::<Vec<_>>();
            self.jump = ItemJump::new(visible.iter().map(String::as_str));
            return true;
        }

        match self.items(layers).navigate(name, count) {
            Some(ItemChange::Mode(selecting)) => self.position.selecting = selecting,
            Some(ItemChange::Select(_)) => self.scroll_mode = ScrollMode::FollowSelection,
            Some(ItemChange::Unchanged) => {}
            None => return false,
        }
        true
    }

    pub fn mouse(&mut self, event: &MouseEvent, rows: &[Layer], lines: usize) {
        self.jump = None;
        match event.kind {
            MouseKind::ScrollDown | MouseKind::ScrollUp => {
                let scroll = self.position.scroll;
                self.position.scroll = if event.kind == MouseKind::ScrollUp {
                    scroll.saturating_sub(lines)
                } else {
                    scroll.saturating_add(lines).min(scroll_limit_with_margin(
                        rows.len(),
                        self.height,
                        5,
                    ))
                };
                self.scroll_mode = ScrollMode::UserControlled;
            }
            MouseKind::Press | MouseKind::DoubleClick | MouseKind::Drag => {
                let row = usize::from(event.row);
                let target = self.position.scroll.saturating_add(row);
                if row < self.height && target < rows.len() {
                    self.items(rows)
                        .choose(target, event.kind == MouseKind::Drag);
                    self.scroll_mode = ScrollMode::FollowSelection;
                }
            }
            MouseKind::Release => {}
        }
    }

    pub fn render(
        &self,
        items: impl ExactSizeIterator<Item = Row>,
        frame: &mut Frame,
        area: PreviewArea,
        focused: bool,
        caret: bool,
    ) -> Vec<FrameRow> {
        let mut rows = Vec::with_capacity(area.height);
        let digits = items.len().to_string().len();
        let gutter = (digits + 2).min(area.width - 1);
        let width = area.width - gutter;
        let jump = self.jump.as_ref();
        if focused && let Some(jump) = jump {
            frame.prompt = jump.prompt();
        }
        for (index, item) in items
            .enumerate()
            .skip(self.position.scroll)
            .take(area.height)
        {
            let id = item.id.to_string();
            let current = focused && self.position.selection.primary.as_ref() == Some(&id);
            let style = if self.position.selection.selected.contains(&id) {
                RowStyle::named(zess_ui::SELECTION_STYLE)
            } else {
                RowStyle::named("")
            };
            let marker = if item.modified { " *" } else { "" };
            let (bytes, _) = zess_ui::fitting_prefix(
                std::iter::once(item.title.as_str()),
                width.saturating_sub(marker.len()),
            );
            let title = format!("{}{marker}", &item.title[..bytes]);
            let mut number = format!("{:>digits$}  ", index + 1);
            number.truncate(gutter);
            let row = DisplayRow {
                id,
                text: fit(&title, width),
                ..Default::default()
            };
            let mut spans = item_label(&row, &style, jump);
            spans.insert(
                0,
                span(number, if current { "linenr.current" } else { "linenr" }),
            );
            rows.push(FrameRow { spans });
            if current && caret && jump.is_none() {
                frame.cursor = Some((
                    u16::try_from(area.x + gutter).expect("the pane fits the terminal width"),
                    u16::try_from(area.y + index - self.position.scroll)
                        .expect("the pane fits the terminal height"),
                ));
                frame.cursor_shape = if self.position.selecting {
                    CursorShape::Underline
                } else {
                    CursorShape::Block
                };
            }
        }
        rows
    }
}
