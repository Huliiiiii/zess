#[derive(Clone, Copy, PartialEq)]
pub enum ProjectEditsCommand {
    Previous,
    Next,
    OpenSource,
    ChangePage { forward: bool },
}

impl ProjectEditsCommand {
    const ACTIONS: &[(Self, &str, &str, &str)] = &[
        (
            Self::Previous,
            "project-edits",
            "project-edits.previous",
            "Go to the previous edit",
        ),
        (
            Self::Next,
            "project-edits",
            "project-edits.next",
            "Go to the next edit",
        ),
        (
            Self::OpenSource,
            "project-edits",
            "project-edits.open-source",
            "Open the full file at the cursor",
        ),
        (
            Self::Previous,
            "project-results",
            "project-results.previous",
            "Go to the previous match",
        ),
        (
            Self::Next,
            "project-results",
            "project-results.next",
            "Go to the next match",
        ),
        (
            Self::OpenSource,
            "project-results",
            "project-results.open-source",
            "Open the full file at the cursor",
        ),
        (
            Self::ChangePage { forward: true },
            "project-results",
            "project-results.next-page",
            "Go to the next page of matches",
        ),
        (
            Self::ChangePage { forward: false },
            "project-results",
            "project-results.previous-page",
            "Go to the previous page of matches",
        ),
    ];

    pub fn action_infos() -> impl Iterator<Item = (&'static str, &'static str)> {
        Self::ACTIONS
            .iter()
            .map(|&(_, _, id, description)| (id, description))
    }

    pub fn parse(name: &str) -> Option<(Self, &'static str)> {
        Self::ACTIONS
            .iter()
            .find(|(_, _, id, _)| *id == name)
            .map(|&(command, scope, _, _)| (command, scope))
    }
}
