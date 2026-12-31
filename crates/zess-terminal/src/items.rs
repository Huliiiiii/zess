use zess_plugin::{DataCommand, ItemNavigation, ItemSelection, PageDataSource};
use zess_protocol::workspace_view::Layer;
use zess_ui::{
    DisplayRow, HalfPageScroll, ItemJump, JumpInput, MouseKind, RowStyle, ScrollDirection, Span,
    scroll_limit_with_margin, scroll_with_margin,
};

pub(crate) enum Rows<'a> {
    Page(&'a [DisplayRow], PageDataSource),
    Stack(&'a [Layer]),
}

impl Rows<'_> {
    const fn len(&self) -> usize {
        match self {
            Self::Page(rows, _) => rows.len(),
            Self::Stack(layers) => layers.len(),
        }
    }

    const fn selectable(&self, index: usize) -> bool {
        match self {
            Self::Page(rows, _) => !rows[index].id.is_empty(),
            Self::Stack(_) => true,
        }
    }

    fn get(&self, index: usize) -> Option<String> {
        match self {
            Self::Page(rows, _) => Some(rows.get(index)?.id.clone()),
            Self::Stack(layers) => Some(layers.iter().rev().nth(index)?.id.to_string()),
        }
    }

    pub(crate) fn position(&self, id: Option<&str>) -> Option<usize> {
        let id = id?;
        match self {
            Self::Page(rows, _) => rows.iter().position(|row| row.id == id),
            Self::Stack(layers) => {
                let id = id.parse::<u64>().ok()?;
                layers.iter().rev().position(|layer| layer.id == id)
            }
        }
    }

    fn jump(&self, scroll: usize, height: usize) -> Option<ItemJump> {
        match self {
            Self::Page(rows, _) => ItemJump::new(
                rows.iter()
                    .skip(scroll)
                    .take(height)
                    .map(|row| row.id.as_str()),
            ),
            Self::Stack(layers) => {
                let visible = layers
                    .iter()
                    .rev()
                    .skip(scroll)
                    .take(height)
                    .map(|layer| layer.id.to_string())
                    .collect::<Vec<_>>();
                ItemJump::new(visible.iter().map(String::as_str))
            }
        }
    }

    pub(crate) fn scroll(
        &self,
        scroll: usize,
        height: usize,
        kind: MouseKind,
        lines: usize,
    ) -> usize {
        let lines = isize::try_from(lines).unwrap_or(isize::MAX);
        let delta = if kind == MouseKind::ScrollUp {
            -lines
        } else {
            lines
        };
        scroll
            .saturating_add_signed(delta)
            .min(scroll_limit_with_margin(self.len(), height, 5))
    }

    fn ids(&self, indices: impl Iterator<Item = usize>) -> Vec<String> {
        indices
            .filter(|&index| self.selectable(index))
            .filter_map(|index| self.get(index))
            .collect()
    }
}

pub(crate) struct ItemView<'a> {
    pub scroll: usize,
    pub height: usize,
    pub selected: &'a [String],
    pub jump: Option<&'a ItemJump>,
}

impl ItemView<'_> {
    pub(crate) fn visible<I: Iterator>(
        &self,
        rows: I,
    ) -> impl Iterator<Item = (usize, I::Item)> + use<I> {
        rows.enumerate().skip(self.scroll).take(self.height)
    }

    pub(crate) fn label(
        &self,
        row: &DisplayRow,
        style: &RowStyle<'_>,
        role: Option<&str>,
    ) -> Vec<Span> {
        if let Some(role) = role {
            style.item_label_with_style(row, self.jump, 0..row.text.len(), role)
        } else {
            zess_ui::item_label(row, style, self.jump)
        }
    }

    pub(crate) fn style<'a>(&self, row: &'a DisplayRow) -> RowStyle<'a> {
        if !self.selected.contains(&row.id) {
            RowStyle::named(&row.style)
        } else if row.style.is_empty() {
            RowStyle::named(zess_ui::SELECTION_STYLE)
        } else {
            RowStyle::selected(&row.style)
        }
    }
}

pub(crate) enum ItemInput<'a> {
    Command(DataCommand, usize),
    Key(&'a str),
    Mouse {
        kind: MouseKind,
        row: Option<usize>,
        lines: usize,
    },
}

pub(crate) enum ItemChange {
    Scroll,
    Mode(bool),
    Select(ItemNavigation),
    Unchanged,
}

pub(crate) struct Items<'a> {
    pub rows: Rows<'a>,
    pub selection: &'a mut ItemSelection,
    pub selecting: bool,
    pub jump: &'a mut Option<ItemJump>,
    pub scroll: &'a mut usize,
    pub height: usize,
}

impl Items<'_> {
    pub(crate) fn update(&mut self, input: ItemInput<'_>) -> Option<ItemChange> {
        match input {
            ItemInput::Command(command, count) => self.navigate(command, count),
            ItemInput::Key(key) => {
                match self.jump.take()?.input(key) {
                    JumpInput::Waiting(jump) => *self.jump = Some(jump),
                    JumpInput::Cancelled => {}
                    JumpInput::Selected(id) => {
                        if let Some(row) = self.rows.position(Some(&id))
                            && self.choose(row, false)
                        {
                            return Some(ItemChange::Select(ItemNavigation::Jump));
                        }
                    }
                }
                Some(ItemChange::Unchanged)
            }
            ItemInput::Mouse { kind, row, lines } => match kind {
                MouseKind::ScrollDown | MouseKind::ScrollUp => {
                    *self.scroll = self.rows.scroll(*self.scroll, self.height, kind, lines);
                    Some(ItemChange::Scroll)
                }
                MouseKind::Press | MouseKind::DoubleClick | MouseKind::Drag => {
                    if let Some(row) = row.filter(|&row| row < self.height)
                        && self.choose(self.scroll.saturating_add(row), kind == MouseKind::Drag)
                    {
                        *self.jump = None;
                        return Some(ItemChange::Select(ItemNavigation::Jump));
                    }
                    Some(ItemChange::Unchanged)
                }
                MouseKind::Release => None,
            },
        }
    }

    fn choose(&mut self, row: usize, extend: bool) -> bool {
        let Some(target) = self.rows.get(row).filter(|id| !id.is_empty()) else {
            return false;
        };
        if extend || self.selecting {
            let anchor = self
                .rows
                .position(self.selection.anchor.as_deref())
                .unwrap_or(row);
            self.selection.selected = self.rows.ids(anchor.min(row)..=anchor.max(row));
        } else {
            self.selection.selected = vec![target.clone()];
            self.selection.anchor = Some(target.clone());
        }
        self.selection.primary = Some(target);
        *self.scroll = scroll_with_margin(*self.scroll, row, self.height, 5);
        true
    }

    fn navigate(&mut self, command: DataCommand, count: usize) -> Option<ItemChange> {
        let rows = &self.rows;
        let selection = &mut *self.selection;
        let current = rows.position(selection.primary.as_deref()).unwrap_or(0);
        let step = |down: bool, count: usize| {
            if down {
                (current + 1..rows.len())
                    .filter(|&row| rows.selectable(row))
                    .take(count)
                    .last()
            } else {
                (0..current)
                    .rev()
                    .filter(|&row| rows.selectable(row))
                    .take(count)
                    .last()
            }
            .unwrap_or(current)
        };
        let mut page_scroll = None;
        let target = match command {
            DataCommand::Escape | DataCommand::KeepPrimary => {
                selection.selected = selection.primary.iter().cloned().collect();
                selection.anchor.clone_from(&selection.primary);
                return Some(ItemChange::Mode(false));
            }
            DataCommand::SelectMode => {
                selection.anchor.clone_from(&selection.primary);
                return Some(ItemChange::Mode(!self.selecting));
            }
            DataCommand::SelectAll => {
                selection.selected = rows.ids(0..rows.len());
                return Some(ItemChange::Select(ItemNavigation::Jump));
            }
            DataCommand::MoveDown | DataCommand::ExtendLines => step(true, count),
            DataCommand::MoveUp => step(false, count),
            DataCommand::Tree(motion) => {
                let Rows::Page(display, source) = rows else {
                    return None;
                };
                let Some(target) = motion.target(display, *source, current, count) else {
                    return Some(ItemChange::Unchanged);
                };
                target
            }
            DataCommand::GotoFirst | DataCommand::GotoLast if count > 1 => (0..rows.len())
                .filter(|&row| rows.selectable(row))
                .take(count)
                .last()
                .unwrap_or(0),
            DataCommand::GotoFirst => (0..rows.len())
                .find(|&row| rows.selectable(row))
                .unwrap_or(0),
            DataCommand::GotoLast => (0..rows.len())
                .rfind(|&row| rows.selectable(row))
                .unwrap_or(0),
            DataCommand::PageHalfDown | DataCommand::PageHalfUp => {
                let down = command == DataCommand::PageHalfDown;
                let direction = if down {
                    ScrollDirection::Down
                } else {
                    ScrollDirection::Up
                };
                let scroll = HalfPageScroll::new(self.height, count, direction);
                let target = step(down, scroll.distance());
                page_scroll = Some(scroll.viewport_start(*self.scroll, target, 5));
                target
            }
            DataCommand::CopySelectionDown => {
                let target = step(true, 1);
                let Some(id) = rows.get(target).filter(|id| !id.is_empty()) else {
                    return Some(ItemChange::Unchanged);
                };
                if !selection.selected.contains(&id) {
                    selection.selected.push(id.clone());
                }
                selection.primary = Some(id.clone());
                selection.anchor = Some(id);
                *self.scroll = scroll_with_margin(*self.scroll, target, self.height, 5);
                return Some(ItemChange::Select(ItemNavigation::Step));
            }
            DataCommand::GotoWord => {
                *self.jump = rows.jump(*self.scroll, self.height);
                return Some(ItemChange::Unchanged);
            }
            DataCommand::Refresh | DataCommand::Filter | DataCommand::SelectRegister => {
                return None;
            }
        };
        if !self.choose(target, command == DataCommand::ExtendLines) {
            return Some(ItemChange::Unchanged);
        }
        if let Some(scroll) = page_scroll {
            *self.scroll = scroll;
        }
        let step = count == 1
            && matches!(
                command,
                DataCommand::MoveUp | DataCommand::MoveDown | DataCommand::ExtendLines
            );
        let navigation = if step {
            ItemNavigation::Step
        } else {
            ItemNavigation::Jump
        };
        Some(ItemChange::Select(navigation))
    }
}
