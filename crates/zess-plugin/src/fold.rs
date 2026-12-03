#[derive(Clone, Copy)]
pub enum ProjectDiffFoldCommand {
    Toggle,
    Open,
    Close,
    OpenAll,
    CloseAll,
    Next,
    Previous,
}

impl ProjectDiffFoldCommand {
    pub const ALL: [Self; 7] = [
        Self::Toggle,
        Self::Open,
        Self::Close,
        Self::OpenAll,
        Self::CloseAll,
        Self::Next,
        Self::Previous,
    ];

    const fn name(self) -> &'static str {
        match self {
            Self::Toggle => "toggle-fold",
            Self::Open => "open-fold",
            Self::Close => "close-fold",
            Self::OpenAll => "open-all-folds",
            Self::CloseAll => "close-all-folds",
            Self::Next => "next-fold",
            Self::Previous => "previous-fold",
        }
    }

    pub fn command_id(self) -> String {
        format!("git.project-diff.{}", self.name())
    }

    pub fn action_id(self) -> String {
        format!("git-project-diff.{}", self.name())
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::Toggle => "Toggle fold at cursor",
            Self::Open => "Open fold at cursor",
            Self::Close => "Close fold at cursor",
            Self::OpenAll => "Open all Project Diff folds",
            Self::CloseAll => "Close all Project Diff folds",
            Self::Next => "Go to next fold in file",
            Self::Previous => "Go to previous fold in file",
        }
    }

    pub const fn keys(self) -> [&'static str; 2] {
        match self {
            Self::Toggle => ["z", "a"],
            Self::Open => ["z", "o"],
            Self::Close => ["z", "c"],
            Self::OpenAll => ["z", "R"],
            Self::CloseAll => ["z", "M"],
            Self::Next => ["z", "j"],
            Self::Previous => ["z", "k"],
        }
    }

    pub fn parse(id: &str) -> Option<Self> {
        let name = id.strip_prefix("git-project-diff.")?;
        Self::ALL.into_iter().find(|command| command.name() == name)
    }
}
