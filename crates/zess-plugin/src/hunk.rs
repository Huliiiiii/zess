#[derive(Clone, Copy, PartialEq, Eq)]
pub enum HunkMotion {
    Previous,
    Next,
    First,
    Last,
}

impl HunkMotion {
    pub const ALL: [Self; 4] = [Self::Previous, Self::Next, Self::First, Self::Last];
    pub const ALIASES: &[(&str, &str)] = &[
        ("diff.hunk-previous", Self::Previous.id()),
        ("diff.hunk-next", Self::Next.id()),
    ];

    pub const fn id(self) -> &'static str {
        match self {
            Self::Previous => "git.goto_prev_hunk",
            Self::Next => "git.goto_next_hunk",
            Self::First => "git.goto_first_hunk",
            Self::Last => "git.goto_last_hunk",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::Previous => "Go to previous Git hunk",
            Self::Next => "Go to next Git hunk",
            Self::First => "Go to first Git hunk",
            Self::Last => "Go to last Git hunk",
        }
    }

    pub const fn keys(self) -> [&'static str; 2] {
        match self {
            Self::Previous => ["[", "g"],
            Self::Next => ["]", "g"],
            Self::First => ["[", "G"],
            Self::Last => ["]", "G"],
        }
    }

    pub fn parse(id: &str) -> Option<Self> {
        let id = Self::ALIASES
            .iter()
            .find_map(|&(alias, command)| (alias == id).then_some(command))
            .unwrap_or(id);
        Self::ALL.into_iter().find(|motion| motion.id() == id)
    }

    pub const fn forward(self) -> bool {
        matches!(self, Self::Next | Self::First)
    }

    pub const fn is_edge(self) -> bool {
        matches!(self, Self::First | Self::Last)
    }
}
