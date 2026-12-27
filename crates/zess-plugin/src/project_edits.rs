#[derive(Clone, Copy, PartialEq)]
pub enum ProjectEditsCommand {
    Previous,
    Next,
    OpenSource,
}

impl ProjectEditsCommand {
    const ACTIONS: &[(Self, &str, &str)] = &[
        (
            Self::Previous,
            "project-edits.previous",
            "Go to the previous edit",
        ),
        (Self::Next, "project-edits.next", "Go to the next edit"),
        (
            Self::OpenSource,
            "project-edits.open-source",
            "Open the full file at the cursor",
        ),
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
