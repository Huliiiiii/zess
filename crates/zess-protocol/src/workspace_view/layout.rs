use std::collections::BTreeMap;
use std::num::NonZeroU8;

use serde::{Deserialize, Serialize};
pub use zess_plugin::Direction;
use zess_plugin::PreviewArea as Rect;

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Axis {
    Horizontal,
    Vertical,
}

/// Relative sizes of the first (left or top) and second panes.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SplitRatio(NonZeroU8, NonZeroU8);

impl SplitRatio {
    pub const EQUAL: Self = Self(NonZeroU8::MIN, NonZeroU8::MIN);

    pub const fn new(first: u8, second: u8) -> Self {
        Self(
            NonZeroU8::new(first).expect("the first pane should have a positive weight"),
            NonZeroU8::new(second).expect("the second pane should have a positive weight"),
        )
    }

    const fn is_equal(self) -> bool {
        self.0.get() == self.1.get()
    }

    pub fn first_size(self, available: usize) -> usize {
        let first = usize::from(self.0.get());
        let second = usize::from(self.1.get());
        let smaller =
            (available * first.min(second) / (first + second)).max(usize::from(available >= 2));
        if first <= second {
            smaller
        } else {
            available - smaller
        }
    }
}

impl Default for SplitRatio {
    fn default() -> Self {
        Self::EQUAL
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Layout<T> {
    Leaf(T),
    Split {
        axis: Axis,
        #[serde(default)]
        ratio: SplitRatio,
        first: Box<Self>,
        second: Box<Self>,
    },
}

impl<T: Copy + PartialEq> Layout<T> {
    fn first(&self) -> T {
        match self {
            Self::Leaf(value) => *value,
            Self::Split { first, .. } => first.first(),
        }
    }

    pub fn leaves(&self, leaves: &mut Vec<T>) {
        match self {
            Self::Leaf(id) => leaves.push(*id),
            Self::Split { first, second, .. } => {
                first.leaves(leaves);
                second.leaves(leaves);
            }
        }
    }

    pub fn split(&mut self, target: T, new: T, axis: Axis) -> bool {
        self.split_leaf(target, new, axis, false, SplitRatio::EQUAL)
    }

    fn split_leaf(
        &mut self,
        target: T,
        new: T,
        axis: Axis,
        before: bool,
        ratio: SplitRatio,
    ) -> bool {
        match self {
            Self::Leaf(id) if *id == target => {
                self.split_node(new, axis, before, ratio);
                true
            }
            Self::Split { first, second, .. } => {
                first.split_leaf(target, new, axis, before, ratio)
                    || second.split_leaf(target, new, axis, before, ratio)
            }
            Self::Leaf(_) => false,
        }
    }

    fn split_node(&mut self, new: T, axis: Axis, before: bool, ratio: SplitRatio) {
        let current = std::mem::replace(self, Self::Leaf(new));
        let new = Self::Leaf(new);
        let (first, second) = if before {
            (new, current)
        } else {
            (current, new)
        };
        *self = Self::Split {
            axis,
            ratio,
            first: Box::new(first),
            second: Box::new(second),
        };
    }

    fn sibling(&self, target: T) -> Option<(Axis, SplitRatio, bool, &Self)> {
        let Self::Split {
            axis,
            ratio,
            first,
            second,
        } = self
        else {
            return None;
        };
        if matches!(**first, Self::Leaf(id) if id == target) {
            return Some((*axis, *ratio, true, second));
        }
        if matches!(**second, Self::Leaf(id) if id == target) {
            return Some((*axis, *ratio, false, first));
        }
        first.sibling(target).or_else(|| second.sibling(target))
    }

    fn any(&self, predicate: &impl Fn(T) -> bool) -> bool {
        match self {
            Self::Leaf(id) => predicate(*id),
            Self::Split { first, second, .. } => first.any(predicate) || second.any(predicate),
        }
    }

    pub fn remove(self, target: T) -> Option<Self> {
        match self {
            Self::Leaf(id) => (id != target).then_some(Self::Leaf(id)),
            Self::Split {
                axis,
                ratio,
                first,
                second,
            } => match (first.remove(target), second.remove(target)) {
                (Some(first), Some(second)) => Some(Self::Split {
                    axis,
                    ratio,
                    first: Box::new(first),
                    second: Box::new(second),
                }),
                (Some(other), None) | (None, Some(other)) => Some(other),
                _ => None,
            },
        }
    }

    fn children_on_axis<'a>(&'a self, axis: Axis, out: &mut Vec<&'a Self>) {
        match self {
            Self::Split {
                axis: child_axis,
                ratio,
                first,
                second,
            } if *child_axis == axis && ratio.is_equal() => {
                first.children_on_axis(axis, out);
                second.children_on_axis(axis, out);
            }
            _ => out.push(self),
        }
    }

    pub fn page_rectangles(&self, rect: Rect, out: &mut Vec<(T, Rect)>) {
        match self {
            Self::Leaf(id) => out.push((*id, rect)),
            Self::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                let mut children = Vec::new();
                if ratio.is_equal() {
                    self.children_on_axis(*axis, &mut children);
                } else {
                    children.extend([first.as_ref(), second.as_ref()]);
                }
                let count = children.len();
                let gap = usize::from(*axis == Axis::Vertical);
                let extent = match axis {
                    Axis::Vertical => rect.width,
                    Axis::Horizontal => rect.height,
                };
                let mut available = extent.saturating_sub(gap * (count - 1));
                let mut offset = 0;
                for (index, child) in children.into_iter().enumerate() {
                    let size = if index == 0 && !ratio.is_equal() {
                        ratio.first_size(available)
                    } else {
                        available / (count - index)
                    };
                    let area = match axis {
                        Axis::Vertical => Rect {
                            x: rect.x + offset.min(extent),
                            width: size,
                            ..rect
                        },
                        Axis::Horizontal => Rect {
                            y: rect.y + offset,
                            height: size,
                            ..rect
                        },
                    };
                    child.page_rectangles(area, out);
                    available -= size;
                    offset += size + gap;
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentPane {
    pub view_id: u64,
    pub buffer_id: u64,
}

/// The split that closes with a pane, anchored to the panes on its other side.
#[derive(Clone, Debug, PartialEq)]
pub struct PanePosition {
    pub view_id: u64,
    buffer_id: u64,
    axis: Axis,
    ratio: SplitRatio,
    before: bool,
    siblings: Vec<u64>,
    next_view: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DocumentPanes {
    layout: Layout<u64>,
    #[serde(deserialize_with = "super::deserialize_id_map")]
    buffers: BTreeMap<u64, u64>,
    focused_view: u64,
    next_view: u64,
}

impl DocumentPanes {
    pub fn new(view_id: u64, buffer_id: u64) -> Self {
        Self {
            layout: Layout::Leaf(view_id),
            buffers: BTreeMap::from([(view_id, buffer_id)]),
            focused_view: view_id,
            next_view: view_id + 1,
        }
    }

    fn pane(&self, view_id: u64) -> DocumentPane {
        self.get(view_id)
            .expect("each layout leaf has a bound buffer")
    }

    pub fn get(&self, view_id: u64) -> Option<DocumentPane> {
        Some(DocumentPane {
            view_id,
            buffer_id: *self.buffers.get(&view_id)?,
        })
    }

    fn view_ids(&self) -> Vec<u64> {
        let mut views = Vec::with_capacity(self.buffers.len());
        self.layout.leaves(&mut views);
        views
    }

    pub fn panes(&self) -> Vec<DocumentPane> {
        self.view_ids()
            .into_iter()
            .map(|view| self.pane(view))
            .collect()
    }

    /// Reserve a view ID without adding a pane or changing focus.
    pub const fn allocate_view(&mut self) -> u64 {
        let view_id = self.next_view;
        self.next_view += 1;
        view_id
    }

    pub fn preserve_next_view(&mut self, current: &Self) {
        self.next_view = self.next_view.max(current.next_view);
    }

    pub fn active(&self) -> DocumentPane {
        if self.buffers.contains_key(&self.focused_view) {
            self.pane(self.focused_view)
        } else {
            self.pane(self.layout.first())
        }
    }

    pub fn activate_buffer(&mut self, buffer_id: u64) {
        self.set_buffer(self.focused_view, buffer_id);
    }

    pub fn set_buffer(&mut self, view_id: u64, buffer_id: u64) {
        if let Some(buffer) = self.buffers.get_mut(&view_id) {
            *buffer = buffer_id;
        }
    }

    pub fn replace_buffer(&mut self, closed: u64, replacement: u64) {
        for buffer in self.buffers.values_mut() {
            if *buffer == closed {
                *buffer = replacement;
            }
        }
    }

    pub fn split(&mut self, axis: Axis) -> (DocumentPane, DocumentPane) {
        self.split_pane(self.active(), axis, false, SplitRatio::EQUAL)
    }

    pub fn split_at(&mut self, view_id: u64, direction: Direction) -> (DocumentPane, DocumentPane) {
        self.split_at_with_ratio(view_id, direction, SplitRatio::EQUAL)
    }

    pub fn split_at_with_ratio(
        &mut self,
        view_id: u64,
        direction: Direction,
        ratio: SplitRatio,
    ) -> (DocumentPane, DocumentPane) {
        let source = self.pane(view_id);
        let axis = match direction {
            Direction::Left | Direction::Right => Axis::Vertical,
            Direction::Up | Direction::Down => Axis::Horizontal,
        };
        let before = matches!(direction, Direction::Left | Direction::Up);
        self.split_pane(source, axis, before, ratio)
    }

    fn split_pane(
        &mut self,
        source: DocumentPane,
        axis: Axis,
        before: bool,
        ratio: SplitRatio,
    ) -> (DocumentPane, DocumentPane) {
        let target = DocumentPane {
            view_id: self.allocate_view(),
            buffer_id: source.buffer_id,
        };
        self.layout
            .split_leaf(source.view_id, target.view_id, axis, before, ratio);
        self.buffers.insert(target.view_id, target.buffer_id);
        self.focused_view = target.view_id;
        (source, target)
    }

    pub fn focus(&mut self, view_id: u64) -> bool {
        if !self.buffers.contains_key(&view_id) {
            return false;
        }
        self.focused_view = view_id;
        true
    }

    pub fn focus_next(&mut self) {
        let panes = self.view_ids();
        let current = panes
            .iter()
            .position(|&view| view == self.focused_view)
            .unwrap_or(0);
        self.focused_view = panes[(current + 1) % panes.len()];
    }

    /// Capture the position immediately before closing a non-final pane.
    pub fn pane_position(&self, view_id: u64) -> PanePosition {
        let (axis, ratio, before, sibling) = self
            .layout
            .sibling(view_id)
            .expect("a pane being closed should have a sibling");
        let mut siblings = Vec::new();
        sibling.leaves(&mut siblings);
        PanePosition {
            view_id,
            buffer_id: self.buffers[&view_id],
            axis,
            ratio,
            before,
            siblings,
            next_view: self.next_view,
        }
    }

    /// Restore closed panes in reverse order without changing focus.
    pub fn restore_pane(&mut self, position: PanePosition) -> u64 {
        let PanePosition {
            view_id,
            buffer_id,
            axis,
            ratio,
            before,
            siblings,
            next_view,
        } = position;
        let mut node = &mut self.layout;
        // Splits created inside the sibling since the close stay together.
        let sibling = |view| siblings.contains(&view);
        let outside = |view| view < next_view && !sibling(view);
        while node.any(&sibling) && node.any(&outside) {
            let Layout::Split { first, second, .. } = node else {
                unreachable!("a leaf cannot contain both a sibling and an outside pane");
            };
            node = if first.any(&sibling) { first } else { second };
        }
        node.split_node(view_id, axis, before, ratio);
        self.buffers.insert(view_id, buffer_id);
        view_id
    }

    pub fn close(&mut self, view_id: u64) -> bool {
        let panes = self.view_ids();
        if panes.len() == 1 {
            return false;
        }
        let Some(current) = panes.iter().position(|&view| view == view_id) else {
            return false;
        };
        let &next = panes
            .get(current + 1)
            .unwrap_or_else(|| &panes[current.saturating_sub(1)]);
        let layout = std::mem::replace(&mut self.layout, Layout::Leaf(next));
        self.layout = layout.remove(view_id).expect("another pane remains");
        self.buffers.remove(&view_id);
        if self.focused_view == view_id {
            self.focused_view = next;
        }
        true
    }

    pub fn rectangles(&self, area: Rect) -> Vec<(DocumentPane, Rect)> {
        let mut rectangles = Vec::new();
        self.layout.page_rectangles(area, &mut rectangles);
        rectangles
            .into_iter()
            .map(|(view, rect)| (self.pane(view), rect))
            .collect()
    }

    pub fn neighbor(&self, view_id: u64, direction: Direction, area: Rect) -> Option<u64> {
        let mut rectangles = Vec::new();
        self.layout.page_rectangles(area, &mut rectangles);
        direction.adjacent(view_id, &rectangles)
    }

    pub fn focus_direction(&mut self, direction: Direction, area: Rect) {
        if let Some(view_id) = self.neighbor(self.active().view_id, direction, area) {
            self.focused_view = view_id;
        }
    }
}
