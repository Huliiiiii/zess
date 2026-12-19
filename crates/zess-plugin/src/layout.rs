use std::str::FromStr;

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::PreviewArea as Rect;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

impl Direction {
    #[must_use]
    pub const fn opposite(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
            Self::Up => Self::Down,
            Self::Down => Self::Up,
        }
    }

    pub fn adjacent<T: Copy + PartialEq>(self, root: T, rectangles: &[(T, Rect)]) -> Option<T> {
        let (_, current) = rectangles.iter().find(|(id, _)| *id == root)?;
        let horizontal = matches!(self, Self::Left | Self::Right);
        rectangles
            .iter()
            .filter(|(id, rect)| {
                *id != root
                    && match self {
                        Self::Left => rect.x + rect.width <= current.x,
                        Self::Right => rect.x >= current.x + current.width,
                        Self::Up => rect.y + rect.height <= current.y,
                        Self::Down => rect.y >= current.y + current.height,
                    }
            })
            .min_by_key(|(_, rect)| {
                let gap = match self {
                    Self::Left => current.x - rect.x - rect.width,
                    Self::Right => rect.x - current.x - current.width,
                    Self::Up => current.y - rect.y - rect.height,
                    Self::Down => rect.y - current.y - current.height,
                };
                if horizontal {
                    (
                        gap,
                        (rect.y * 2 + rect.height).abs_diff(current.y * 2 + current.height),
                    )
                } else {
                    (
                        gap,
                        (rect.x * 2 + rect.width).abs_diff(current.x * 2 + current.width),
                    )
                }
            })
            .map(|(id, _)| *id)
    }
}

impl FromStr for Direction {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "left" => Ok(Self::Left),
            "right" => Ok(Self::Right),
            "up" => Ok(Self::Up),
            "down" => Ok(Self::Down),
            _ => bail!("expected left, right, up or down, got {value:?}"),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Placement {
    #[default]
    Current,
    Split(Direction),
}

impl Placement {
    pub fn parse(options: &Value) -> Result<Self> {
        match options.get("placement") {
            None => Ok(Self::Current),
            Some(value) if value == "current" => Ok(Self::Current),
            Some(value) => Ok(Self::Split(
                value
                    .as_str()
                    .context("placement must be a string")?
                    .parse()
                    .context("invalid stack-manager placement")?,
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GitLayoutOptions {
    pub sidebar_side: Direction,
    pub split_direction: Direction,
}

impl Default for GitLayoutOptions {
    fn default() -> Self {
        Self {
            sidebar_side: Direction::Left,
            split_direction: Direction::Right,
        }
    }
}

impl GitLayoutOptions {
    pub fn parse(options: &Value) -> Result<Self> {
        let mut layout = Self::default();
        for (key, direction) in [
            ("sidebar-side", &mut layout.sidebar_side),
            ("split-direction", &mut layout.split_direction),
        ] {
            if let Some(value) = options.get(key) {
                *direction = value
                    .as_str()
                    .with_context(|| format!("{key} must be a string"))?
                    .parse()
                    .with_context(|| format!("invalid git {key}"))?;
            }
        }
        Ok(layout)
    }
}
