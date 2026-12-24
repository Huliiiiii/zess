use zess_ui::ScrollDirection;

use crate::HunkMotion;

#[derive(Clone, Copy)]
pub enum DiffEdge {
    First,
    Last,
}

#[derive(Clone, Copy)]
pub enum DiffSelectionCommand {
    Move(ScrollDirection),
    GotoEdge(DiffEdge),
    HalfPage(ScrollDirection),
    ToggleMode,
    ToggleRange,
    CancelRange,
    SelectHunk,
    MoveHunk(HunkMotion),
}

impl DiffSelectionCommand {
    const ACTIONS: &[(Self, &str, &str)] = &[
        (
            Self::Move(ScrollDirection::Down),
            "diff.move-next",
            "Move selection down",
        ),
        (
            Self::Move(ScrollDirection::Up),
            "diff.move-previous",
            "Move selection up",
        ),
        (
            Self::GotoEdge(DiffEdge::First),
            "diff.goto-first",
            "Go to first diff line",
        ),
        (
            Self::GotoEdge(DiffEdge::Last),
            "diff.goto-last",
            "Go to last diff line",
        ),
        (
            Self::HalfPage(ScrollDirection::Down),
            "diff.page-half-down",
            "Scroll half-page down",
        ),
        (
            Self::HalfPage(ScrollDirection::Up),
            "diff.page-half-up",
            "Scroll half-page up",
        ),
        (
            Self::ToggleMode,
            "diff.toggle-selection",
            "Switch line or hunk selection",
        ),
        (
            Self::ToggleRange,
            "diff.range-selection",
            "Toggle range selection",
        ),
        (
            Self::CancelRange,
            "diff.cancel-range-selection",
            "Cancel diff range selection",
        ),
        (Self::SelectHunk, "diff.select-hunk", "Select change block"),
    ];

    pub fn action_infos() -> impl Iterator<Item = (&'static str, &'static str)> {
        Self::ACTIONS
            .iter()
            .map(|&(_, id, description)| (id, description))
            .chain(HunkMotion::ALL.map(|motion| (motion.id(), motion.description())))
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ACTIONS
            .iter()
            .find_map(|&(command, id, _)| (id == name).then_some(command))
            .or_else(|| HunkMotion::parse(name).map(Self::MoveHunk))
    }
}
