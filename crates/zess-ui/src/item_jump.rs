use std::collections::HashSet;

const LETTERS: &[u8; 26] = b"abcdefghijklmnopqrstuvwxyz";

pub struct ItemJump {
    targets: Vec<String>,
    first: Option<u8>,
}

pub enum JumpInput {
    Waiting(ItemJump),
    Selected(String),
    Cancelled,
}

impl ItemJump {
    pub fn new<'a>(visible_ids: impl Iterator<Item = &'a str>) -> Option<Self> {
        let mut seen = HashSet::new();
        let targets = visible_ids
            .filter(|id| !id.is_empty() && seen.insert(*id))
            .take(LETTERS.len().pow(2))
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if targets.is_empty() {
            None
        } else {
            Some(Self {
                targets,
                first: None,
            })
        }
    }

    pub fn label(&self, id: &str) -> Option<String> {
        let index = self.targets.iter().position(|target| target == id)?;
        let first = char::from(LETTERS[index / LETTERS.len()]);
        let second = char::from(LETTERS[index % LETTERS.len()]);
        Some(format!("{first}{second}"))
    }

    pub fn prompt(&self) -> String {
        self.first.map_or_else(
            || {
                format!(
                    "Goto item: type a highlighted label · {} to cancel",
                    crate::KeyLabel("Esc")
                )
            },
            |first| {
                format!(
                    "Goto item: {}_ · type the second letter · {} to cancel",
                    char::from(LETTERS[usize::from(first)]),
                    crate::KeyLabel("Esc")
                )
            },
        )
    }

    pub fn input(mut self, key: &str) -> JumpInput {
        let [key] = *key.as_bytes() else {
            return JumpInput::Cancelled;
        };
        if !key.is_ascii_lowercase() {
            return JumpInput::Cancelled;
        }
        let letter = key - b'a';
        match self.first {
            Some(first) => {
                let index = usize::from(first) * LETTERS.len() + usize::from(letter);
                self.targets
                    .get(index)
                    .cloned()
                    .map_or(JumpInput::Cancelled, JumpInput::Selected)
            }
            None if usize::from(letter) * LETTERS.len() < self.targets.len() => {
                self.first = Some(letter);
                JumpInput::Waiting(self)
            }
            None => JumpInput::Cancelled,
        }
    }
}
