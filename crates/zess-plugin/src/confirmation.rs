use std::fmt::Write as _;

use anyhow::{Result, bail, ensure};
use unicode_width::UnicodeWidthChar;

use zess_ui::KeyLabel;

use crate::{CommandCatalog, Keymap};

pub const CONFIRMATION_KEY_SCOPE: &str = "confirmation";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfirmationAction {
    Confirm,
    Cancel,
}

pub struct ConfirmationKeys {
    confirm: Vec<String>,
    cancel: Vec<String>,
}

impl ConfirmationKeys {
    pub fn resolve(keymap: &Keymap, catalog: &CommandCatalog) -> Result<Self> {
        let mut confirm = Vec::new();
        let mut cancel = Vec::new();
        for binding in keymap.effective_bindings(&[CONFIRMATION_KEY_SCOPE], "prompt") {
            let [key] = binding.keys else {
                bail!("confirmation requires a single key, got {:?}", binding.keys);
            };
            ensure!(
                is_confirmation_key(key),
                "unsupported confirmation key {key:?}"
            );
            ensure!(
                binding.argument.is_none(),
                "confirmation key {key:?} cannot take an argument"
            );
            let command = catalog
                .resolve(binding.command)
                .filter(|command| command.native);
            match command.map(|command| command.id.as_str()) {
                Some("prompt.submit") => confirm.push(key.clone()),
                Some("prompt.cancel") => cancel.push(key.clone()),
                _ => bail!(
                    "confirmation key {key:?} requires prompt.submit or prompt.cancel, got {}",
                    binding.command
                ),
            }
        }
        ensure!(
            !confirm.is_empty(),
            "confirmation requires a key for prompt.submit"
        );
        ensure!(
            !cancel.is_empty(),
            "confirmation requires a key for prompt.cancel"
        );
        cancel.sort_by_key(|key| key == "Esc");
        Ok(Self { confirm, cancel })
    }

    pub fn action(&self, key: &str) -> Option<ConfirmationAction> {
        let key = match key {
            " " => "space",
            "C- " => "C-space",
            "A- " => "A-space",
            "C-A- " => "C-A-space",
            key => key,
        };
        if self.confirm.iter().any(|binding| binding == key) {
            Some(ConfirmationAction::Confirm)
        } else if self.cancel.iter().any(|binding| binding == key) {
            Some(ConfirmationAction::Cancel)
        } else {
            None
        }
    }

    pub fn choices(&self) -> [(String, &'static str); 2] {
        [(&self.confirm, "Confirm"), (&self.cancel, "Cancel")].map(|(keys, label)| {
            let mut choices = String::new();
            for key in keys {
                if !choices.is_empty() {
                    choices.push('/');
                }
                write!(choices, "{}", KeyLabel(key)).unwrap();
            }
            (choices, label)
        })
    }
}

// Match the terminal's confirmation_key and encode_key.
fn is_confirmation_key(key: &str) -> bool {
    match key {
        "Esc" | "Enter" | "Backspace" | "Delete" | "Tab" | "S-Tab" | "Left" | "Right" | "Up"
        | "Down" | "Home" | "End" | "PageUp" | "PageDown" | "space" | "C-space" | "A-space"
        | "C-A-space" => true,
        _ => {
            let control = key.strip_prefix("C-");
            let character = control.unwrap_or(key);
            let character = character.strip_prefix("A-").unwrap_or(character);
            character.parse::<char>().is_ok_and(|ch| {
                !ch.is_whitespace()
                    && ch.width().is_some_and(|width| width > 0)
                    && (control.is_none() || !ch.is_ascii_uppercase())
            })
        }
    }
}
