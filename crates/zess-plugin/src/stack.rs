use std::str::FromStr;

use anyhow::{Context, Result, bail, ensure};

use crate::Direction;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RowRange {
    #[default]
    Selection,
    BeforeSelection,
    AfterSelection,
    All,
}

impl FromStr for RowRange {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "" | "selection" => Ok(Self::Selection),
            "before-selection" => Ok(Self::BeforeSelection),
            "after-selection" => Ok(Self::AfterSelection),
            "all" => Ok(Self::All),
            _ => bail!("unknown row range {value:?}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StackCommand {
    OpenManager,
    SaveAndRemove,
    ForceRemove,
    MoveTo(usize),
    Move(Direction),
    Split(Direction),
    Select(RowRange),
    Yank(RowRange),
    Delete(RowRange),
    DeleteWithoutYank(RowRange),
    PasteBefore,
    PasteAfter,
    Undo,
    Redo,
}

impl StackCommand {
    const ACTIONS: &[(Self, &str, &str)] = &[
        (
            Self::OpenManager,
            "stack.open-manager",
            "Open Stack Manager",
        ),
        (Self::Undo, "stack.undo", "Undo the last stack edit"),
        (Self::Redo, "stack.redo", "Redo the last stack edit"),
        (
            Self::SaveAndRemove,
            "stack.save-and-remove",
            "Save and remove selected layers",
        ),
        (
            Self::ForceRemove,
            "stack.force-remove",
            "Remove selected layers without saving",
        ),
        (
            Self::Move(Direction::Left),
            "stack.move-left",
            "Move layers left",
        ),
        (
            Self::Move(Direction::Right),
            "stack.move-right",
            "Move layers right",
        ),
        (Self::Move(Direction::Up), "stack.move-up", "Move layers up"),
        (
            Self::Move(Direction::Down),
            "stack.move-down",
            "Move layers down",
        ),
        (
            Self::Split(Direction::Left),
            "stack.split-left",
            "Move layers to new pane on left",
        ),
        (
            Self::Split(Direction::Right),
            "stack.split-right",
            "Move layers to new pane on right",
        ),
        (
            Self::Split(Direction::Up),
            "stack.split-up",
            "Move layers to new pane above",
        ),
        (
            Self::Split(Direction::Down),
            "stack.split-down",
            "Move layers to new pane below",
        ),
    ];

    pub fn action_infos() -> impl Iterator<Item = (&'static str, &'static str)> {
        Self::ACTIONS
            .iter()
            .map(|&(_, name, description)| (name, description))
            .chain([
                ("stack.move-to", "Move selected layers to a row"),
                ("data.select", "Select a range of layers"),
            ])
    }

    pub fn parse(name: &str, argument: Option<&str>) -> Result<Option<Self>> {
        let argument = argument.unwrap_or_default();
        let command = match name {
            "stack.move-to" => {
                let row = argument.parse().context("expected a destination row")?;
                ensure!(row > 0, "destination rows start at 1");
                return Ok(Some(Self::MoveTo(row)));
            }
            "data.select" => return Ok(Some(Self::Select(argument.parse()?))),
            "yank" => return Ok(Some(Self::Yank(argument.parse()?))),
            "delete" => return Ok(Some(Self::Delete(argument.parse()?))),
            "delete-without-yank" => return Ok(Some(Self::DeleteWithoutYank(argument.parse()?))),
            "data.select-all" => Self::Select(RowRange::All),
            "paste-before" => Self::PasteBefore,
            "paste-after" => Self::PasteAfter,
            "undo" => Self::Undo,
            "redo" => Self::Redo,
            _ => {
                let Some(&(command, _, _)) = Self::ACTIONS.iter().find(|(_, id, _)| *id == name)
                else {
                    return Ok(None);
                };
                command
            }
        };
        ensure!(argument.is_empty(), "{name} takes no argument");
        Ok(Some(command))
    }

    pub const fn range(self) -> RowRange {
        match self {
            Self::Select(range)
            | Self::Yank(range)
            | Self::Delete(range)
            | Self::DeleteWithoutYank(range) => range,
            _ => RowRange::Selection,
        }
    }

    pub(super) fn description(self) -> Option<String> {
        let action = match self {
            Self::MoveTo(row) => return Some(format!("Move selected layers to row {row}")),
            Self::Select(RowRange::Selection) => return Some("Keep the current selection".into()),
            Self::Select(_) => "Select",
            Self::Yank(_) => "Yank",
            Self::Delete(_) => "Yank and delete",
            Self::DeleteWithoutYank(_) => "Delete",
            _ => return None,
        };
        let layers = match self.range() {
            RowRange::Selection => "selected layers",
            RowRange::BeforeSelection => "layers above the selection",
            RowRange::AfterSelection => "layers below the selection",
            RowRange::All => "all layers",
        };
        if matches!(self, Self::DeleteWithoutYank(_)) {
            Some(format!("{action} {layers} without yanking"))
        } else {
            Some(format!("{action} {layers}"))
        }
    }
}
