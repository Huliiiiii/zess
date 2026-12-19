use zess_plugin::{ItemNavigation, ItemSelection};
use zess_protocol::workspace_view::Layer;
use zess_ui::{DisplayRow, HalfPageScroll, ScrollDirection, scroll_with_margin};

pub(crate) enum Rows<'a> {
    Page(&'a [DisplayRow]),
    Stack(&'a [Layer]),
}

impl Rows<'_> {
    const fn len(&self) -> usize {
        match self {
            Self::Page(rows) => rows.len(),
            Self::Stack(layers) => layers.len(),
        }
    }

    const fn selectable(&self, index: usize) -> bool {
        match self {
            Self::Page(rows) => !rows[index].id.is_empty(),
            Self::Stack(_) => true,
        }
    }

    fn get(&self, index: usize) -> Option<String> {
        match self {
            Self::Page(rows) => Some(rows.get(index)?.id.clone()),
            Self::Stack(layers) => Some(layers.iter().rev().nth(index)?.id.to_string()),
        }
    }

    pub(crate) fn position(&self, id: Option<&str>) -> Option<usize> {
        let id = id?;
        match self {
            Self::Page(rows) => rows.iter().position(|row| row.id == id),
            Self::Stack(layers) => {
                let id = id.parse::<u64>().ok()?;
                layers.iter().rev().position(|layer| layer.id == id)
            }
        }
    }

    fn ids(&self, indices: impl Iterator<Item = usize>) -> Vec<String> {
        indices
            .filter(|&index| self.selectable(index))
            .filter_map(|index| self.get(index))
            .collect()
    }
}

pub(crate) enum ItemChange {
    Mode(bool),
    Select(ItemNavigation),
    Unchanged,
}

pub(crate) struct Items<'a> {
    pub rows: Rows<'a>,
    pub selection: &'a mut ItemSelection,
    pub selecting: bool,
    pub scroll: &'a mut usize,
    pub height: usize,
}

impl Items<'_> {
    pub(crate) fn choose(&mut self, row: usize, extend: bool) -> bool {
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

    pub(crate) fn navigate(&mut self, name: &str, count: usize) -> Option<ItemChange> {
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
        let target = match name {
            "data.escape" | "data.keep-primary" => {
                selection.selected = selection.primary.iter().cloned().collect();
                selection.anchor.clone_from(&selection.primary);
                return Some(ItemChange::Mode(false));
            }
            "data.select-mode" => {
                selection.anchor.clone_from(&selection.primary);
                return Some(ItemChange::Mode(!self.selecting));
            }
            "data.select-all" => {
                selection.selected = rows.ids(0..rows.len());
                return Some(ItemChange::Select(ItemNavigation::Jump));
            }
            "data.move-down" | "data.extend-lines" => step(true, count),
            "data.move-up" => step(false, count),
            "data.goto-first" | "data.goto-last" if count > 1 => (0..rows.len())
                .filter(|&row| rows.selectable(row))
                .take(count)
                .last()
                .unwrap_or(0),
            "data.goto-first" => (0..rows.len())
                .find(|&row| rows.selectable(row))
                .unwrap_or(0),
            "data.goto-last" => (0..rows.len())
                .rfind(|&row| rows.selectable(row))
                .unwrap_or(0),
            "data.page-half-down" | "data.page-half-up" => {
                let down = name == "data.page-half-down";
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
            "data.copy-selection-down" => {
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
            _ => return None,
        };
        if !self.choose(target, name == "data.extend-lines") {
            return Some(ItemChange::Unchanged);
        }
        if let Some(scroll) = page_scroll {
            *self.scroll = scroll;
        }
        let step = count == 1
            && matches!(
                name,
                "data.move-up" | "data.move-down" | "data.extend-lines"
            );
        let navigation = if step {
            ItemNavigation::Step
        } else {
            ItemNavigation::Jump
        };
        Some(ItemChange::Select(navigation))
    }
}
