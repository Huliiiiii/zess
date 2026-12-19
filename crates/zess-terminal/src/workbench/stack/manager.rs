use std::collections::HashSet;

use crate::workbench::presentation::span;
use zess_plugin::{ItemSelection, ModeId, PreviewArea};
use zess_protocol::workspace_view::ManagerPosition;
use zess_ui::{
    CursorShape, DisplayRow, Frame, FrameRow, HalfPageScroll, ItemJump, JumpInput, MouseEvent,
    MouseKind, RowStyle, ScrollDirection, ScrollMode, fit, item_label, scroll_limit_with_margin,
    scroll_with_margin,
};

pub(in crate::workbench) struct Row {
    pub id: u64,
    pub title: String,
    pub modified: bool,
}

struct Jump {
    labels: ItemJump,
    ids: Vec<u64>,
}

pub(in crate::workbench) struct Manager {
    pub position: ManagerPosition,
    height: usize,
    scroll_mode: ScrollMode,
    jump: Option<Jump>,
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

    pub fn selected(&self, rows: &[Row]) -> Vec<u64> {
        let ids = self
            .position
            .selection
            .selected
            .iter()
            .filter_map(|id| id.parse::<u64>().ok())
            .collect::<HashSet<_>>();
        let mut selected: Vec<_> = rows
            .iter()
            .map(|row| row.id)
            .filter(|id| ids.contains(id))
            .collect();
        if selected.is_empty()
            && let Some(row) = rows.first()
        {
            selected.push(row.id);
        }
        selected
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

    fn index(mut ids: impl Iterator<Item = u64>, id: Option<&str>) -> Option<usize> {
        let id = id?.parse::<u64>().ok()?;
        ids.position(|row| row == id)
    }

    fn reconcile(&mut self, rows: &[Row]) -> usize {
        let selection = &mut self.position.selection;
        let Some(primary) =
            Self::index(rows.iter().map(|row| row.id), selection.primary.as_deref())
        else {
            let selected = self.selected(rows);
            self.select(&selected);
            return rows
                .iter()
                .position(|row| Some(&row.id) == selected.first())
                .unwrap_or(0);
        };
        let ids: HashSet<_> = rows.iter().map(|row| row.id).collect();
        selection
            .selected
            .retain(|id| id.parse().is_ok_and(|id: u64| ids.contains(&id)));
        if Self::index(rows.iter().map(|row| row.id), selection.anchor.as_deref()).is_none() {
            selection.anchor.clone_from(&selection.primary);
        }
        primary
    }

    fn viewport(&mut self, rows: &[Row], height: usize) -> usize {
        self.height = height;
        let primary = self.reconcile(rows);
        self.position.scroll = match self.scroll_mode {
            ScrollMode::FollowSelection => {
                scroll_with_margin(self.position.scroll, primary, height, 5)
            }
            ScrollMode::UserControlled => {
                self.position
                    .scroll
                    .min(scroll_limit_with_margin(rows.len(), height, 5))
            }
        };
        primary
    }

    fn choose(&mut self, ids: impl Iterator<Item = u64> + Clone, target: usize, extend: bool) {
        let selection = &mut self.position.selection;
        let primary = ids
            .clone()
            .nth(target)
            .expect("the target belongs to the manager's rows")
            .to_string();
        if extend || self.position.selecting {
            let anchor = Self::index(ids.clone(), selection.anchor.as_deref()).unwrap_or(target);
            selection.selected = ids
                .skip(anchor.min(target))
                .take(anchor.abs_diff(target) + 1)
                .map(|id| id.to_string())
                .collect();
        } else {
            selection.selected = vec![primary.clone()];
            selection.anchor = Some(primary.clone());
        }
        selection.primary = Some(primary);
        self.position.scroll = scroll_with_margin(self.position.scroll, target, self.height, 5);
        self.scroll_mode = ScrollMode::FollowSelection;
    }

    pub fn feed_key(&mut self, key: &str) -> bool {
        let Some(Jump { labels, ids }) = self.jump.take() else {
            return false;
        };
        match labels.input(key) {
            JumpInput::Waiting(labels) => self.jump = Some(Jump { labels, ids }),
            JumpInput::Cancelled => {}
            JumpInput::Selected(id) => {
                let target = Self::index(ids.iter().copied(), Some(&id))
                    .expect("a labelled row belongs to the jump's stack");
                self.choose(ids.iter().copied(), target, false);
            }
        }
        true
    }

    pub fn navigate(&mut self, name: &str, count: usize, rows: &[Row]) -> bool {
        if rows.is_empty() {
            return false;
        }
        let count = count.max(1);
        let current = self.reconcile(rows);
        let last = rows.len() - 1;
        let selection = &mut self.position.selection;
        let target = match name {
            "data.goto-word" => {
                let visible = rows
                    .iter()
                    .skip(self.position.scroll)
                    .take(self.height)
                    .map(|row| row.id.to_string())
                    .collect::<Vec<_>>();
                self.jump = ItemJump::new(visible.iter().map(String::as_str)).map(|labels| Jump {
                    labels,
                    ids: rows.iter().map(|row| row.id).collect(),
                });
                return true;
            }
            "data.escape" | "data.keep-primary" => {
                self.select(&[rows[current].id]);
                return true;
            }
            "data.select-mode" => {
                self.position.selecting = !self.position.selecting;
                selection.anchor.clone_from(&selection.primary);
                return true;
            }
            "data.select-all" => {
                selection.selected = rows.iter().map(|row| row.id.to_string()).collect();
                return true;
            }
            "data.move-up" => current.saturating_sub(count),
            "data.move-down" | "data.extend-lines" => current.saturating_add(count),
            "data.goto-first" => count - 1,
            "data.goto-last" => {
                if count > 1 {
                    count - 1
                } else {
                    last
                }
            }
            "data.page-half-up" | "data.page-half-down" => {
                let direction = if name == "data.page-half-up" {
                    ScrollDirection::Up
                } else {
                    ScrollDirection::Down
                };
                let scroll = HalfPageScroll::new(self.height, count, direction);
                self.position.scroll = scroll.target_row(self.position.scroll);
                scroll.target_row(current)
            }
            "data.copy-selection-down" => {
                let target = (current + 1).min(last);
                let id = rows[target].id.to_string();
                if !selection.selected.contains(&id) {
                    selection.selected.push(id.clone());
                }
                selection.primary = Some(id.clone());
                selection.anchor = Some(id);
                self.scroll_mode = ScrollMode::FollowSelection;
                return true;
            }
            _ => return false,
        };
        self.choose(
            rows.iter().map(|row| row.id),
            target.min(last),
            name == "data.extend-lines",
        );
        true
    }

    pub fn mouse(&mut self, event: &MouseEvent, rows: &[Row], lines: usize) {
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
                    self.choose(
                        rows.iter().map(|row| row.id),
                        target,
                        event.kind == MouseKind::Drag,
                    );
                }
            }
            MouseKind::Release => {}
        }
    }

    pub fn render(
        &mut self,
        items: &[Row],
        frame: &mut Frame,
        area: PreviewArea,
        focused: bool,
        caret: bool,
    ) -> Vec<FrameRow> {
        let primary = self.viewport(items, area.height);
        let mut rows = Vec::with_capacity(area.height);
        let digits = items.len().to_string().len();
        let gutter = (digits + 2).min(area.width - 1);
        let width = area.width - gutter;
        let jump = self.jump.as_ref().map(|jump| &jump.labels);
        if focused && let Some(jump) = jump {
            frame.prompt = jump.prompt();
        }
        for (index, item) in items
            .iter()
            .enumerate()
            .skip(self.position.scroll)
            .take(area.height)
        {
            let current = index == primary && focused;
            let id = item.id.to_string();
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
