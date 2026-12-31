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
