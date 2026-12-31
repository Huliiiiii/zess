use zess_ui::DisplayRow;

use crate::{PageDataSource, file_tree_parent};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TreeMotion {
    Parent,
    FirstChild,
    PreviousSibling,
    NextSibling,
}

impl TreeMotion {
    pub fn target(
        self,
        rows: &[DisplayRow],
        source: PageDataSource,
        current: usize,
        count: usize,
    ) -> Option<usize> {
        let mut target = current;
        for _ in 0..count {
            let Some(next) = self.step(rows, source, target) else {
                break;
            };
            target = next;
        }
        (target != current).then_some(target)
    }

    fn step(self, rows: &[DisplayRow], source: PageDataSource, current: usize) -> Option<usize> {
        let row = rows.get(current)?;
        let parent = source.uses_file_tree().then(|| file_tree_parent(&row.id));
        let sibling = |&index: &usize| {
            rows[index].depth == row.depth
                && parent.is_none_or(|path| file_tree_parent(&rows[index].id) == path)
        };
        match self {
            Self::Parent => (0..current)
                .rev()
                .find(|&index| rows[index].depth < row.depth)
                .filter(|&index| parent.is_none_or(|path| rows[index].id == path)),
            Self::FirstChild => (current + 1..rows.len())
                .take_while(|&index| rows[index].depth > row.depth)
                .find(|&index| {
                    rows[index].depth == row.depth + 1
                        && (!source.uses_file_tree() || file_tree_parent(&rows[index].id) == row.id)
                }),
            Self::PreviousSibling => (0..current)
                .rev()
                .take_while(|&index| rows[index].depth >= row.depth)
                .find(sibling),
            Self::NextSibling => (current + 1..rows.len())
                .take_while(|&index| rows[index].depth >= row.depth)
                .find(sibling),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataCommand {
    SelectRegister,
    Filter,
    SelectMode,
    Escape,
    CopySelectionDown,
    KeepPrimary,
    SelectAll,
    MoveDown,
    MoveUp,
    Tree(TreeMotion),
    GotoWord,
    GotoFirst,
    GotoLast,
    PageHalfDown,
    PageHalfUp,
    ExtendLines,
    Refresh,
}

impl DataCommand {
    const ACTIONS: &[(Self, &str, &str)] = &[
        (
            Self::SelectRegister,
            "data.select-register",
            "Choose the register for the next command",
        ),
        (Self::Filter, "data.filter", "Filter items"),
        (
            Self::SelectMode,
            "data.select-mode",
            "Toggle selection mode",
        ),
        (Self::Escape, "data.escape", "Reset selection"),
        (
            Self::CopySelectionDown,
            "data.copy-selection-down",
            "Add next item to selection",
        ),
        (
            Self::KeepPrimary,
            "data.keep-primary",
            "Keep primary selection",
        ),
        (Self::SelectAll, "data.select-all", "Select all items"),
        (Self::MoveDown, "data.move-down", "Move selection down"),
        (Self::MoveUp, "data.move-up", "Move selection up"),
        (
            Self::Tree(TreeMotion::Parent),
            "data.goto-parent",
            "Go to parent directory",
        ),
        (
            Self::Tree(TreeMotion::FirstChild),
            "data.goto-first-child",
            "Go to first visible child",
        ),
        (
            Self::Tree(TreeMotion::PreviousSibling),
            "data.goto-prev-sibling",
            "Go to previous sibling",
        ),
        (
            Self::Tree(TreeMotion::NextSibling),
            "data.goto-next-sibling",
            "Go to next sibling",
        ),
        (
            Self::GotoWord,
            "data.goto-word",
            "Jump to a two-character item label",
        ),
        (Self::GotoFirst, "data.goto-first", "Go to first item"),
        (Self::GotoLast, "data.goto-last", "Go to last item"),
        (
            Self::PageHalfDown,
            "data.page-half-down",
            "Scroll half-page down",
        ),
        (Self::PageHalfUp, "data.page-half-up", "Scroll half-page up"),
        (
            Self::ExtendLines,
            "data.extend-lines",
            "Extend selection down",
        ),
        (Self::Refresh, "data.refresh", "Refresh buffer"),
    ];

    pub fn action_infos() -> impl Iterator<Item = (&'static str, &'static str)> {
        Self::ACTIONS
            .iter()
            .map(|&(_, id, description)| (id, description))
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ACTIONS
            .iter()
            .find(|(_, id, _)| *id == name)
            .map(|&(command, _, _)| command)
    }
}
