use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestartTarget {
    Client,
    Session,
}

impl RestartTarget {
    const ACTIONS: &[(Self, &str, &str)] = &[
        (
            Self::Client,
            "restart-client",
            "Restart this client and resume the current session",
        ),
        (
            Self::Session,
            "restart-session",
            "Restart the current session and reconnect",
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
            .map(|&(target, _, _)| target)
    }
}
