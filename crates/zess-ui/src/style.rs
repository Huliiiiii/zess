use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

#[cfg(test)]
mod tests;

pub const MATCH_STYLE: &str = "ui.match";
pub const JUMP_LABEL_STYLE: &str = "ui.virtual.jump-label";
pub const SELECTION_MATCH_STYLE: &str = "selection.match";
pub const SELECTION_STYLE: &str = "selection";
const SELECTION_STYLE_PREFIX: &str = "selection.";

pub enum SelectionStyle<'a> {
    Base,
    Scoped(&'a str),
}

impl<'a> SelectionStyle<'a> {
    pub fn parse(role: &'a str) -> Option<Self> {
        if role == SELECTION_STYLE {
            Some(Self::Base)
        } else {
            role.strip_prefix(SELECTION_STYLE_PREFIX).map(Self::Scoped)
        }
    }

    pub fn scoped_role(role: &str) -> String {
        format!("{SELECTION_STYLE_PREFIX}{role}")
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StyleColor {
    #[default]
    Default,
    Indexed(u8),
    Rgb {
        red: u8,
        green: u8,
        blue: u8,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StyleAttribute {
    Bold,
    Dim,
    Italic,
    Underline,
    Blink,
    Reverse,
    Strike,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TextStyle {
    #[serde(default)]
    pub foreground: Option<StyleColor>,
    #[serde(default)]
    pub background: Option<StyleColor>,
    #[serde(default)]
    pub attributes: Vec<StyleAttribute>,
    #[serde(default)]
    pub removed_attributes: Vec<StyleAttribute>,
}

impl TextStyle {
    pub fn reset() -> Self {
        Self {
            foreground: Some(StyleColor::Default),
            background: Some(StyleColor::Default),
            attributes: Vec::new(),
            removed_attributes: vec![
                StyleAttribute::Bold,
                StyleAttribute::Dim,
                StyleAttribute::Italic,
                StyleAttribute::Underline,
                StyleAttribute::Blink,
                StyleAttribute::Reverse,
                StyleAttribute::Strike,
            ],
        }
    }

    #[must_use]
    pub fn patch(mut self, other: &Self) -> Self {
        self.foreground = other.foreground.or(self.foreground);
        self.background = other.background.or(self.background);
        self.attributes
            .retain(|attribute| !other.removed_attributes.contains(attribute));
        for attribute in &other.attributes {
            if !self.attributes.contains(attribute) {
                self.attributes.push(attribute.clone());
            }
        }
        self.removed_attributes
            .retain(|attribute| !other.attributes.contains(attribute));
        for attribute in &other.removed_attributes {
            if !self.removed_attributes.contains(attribute) {
                self.removed_attributes.push(attribute.clone());
            }
        }
        self
    }
}

/// Source colors for channels that depend on the client's terminal background.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TerminalBlends {
    pub backgrounds: BTreeMap<String, [u8; 3]>,
    pub foregrounds: BTreeMap<String, [u8; 3]>,
}

impl TerminalBlends {
    pub const fn is_empty(&self) -> bool {
        self.backgrounds.is_empty() && self.foregrounds.is_empty()
    }

    pub fn apply(&self, styles: &mut HashMap<String, TextStyle>, background: [u8; 3]) {
        let [r, g, b] = background;
        let midpoint = |[red, green, blue]: [u8; 3]| StyleColor::Rgb {
            red: red.midpoint(r),
            green: green.midpoint(g),
            blue: blue.midpoint(b),
        };

        for (role, color) in &self.backgrounds {
            styles.entry(role.clone()).or_default().background = Some(midpoint(*color));
        }

        for (role, color) in &self.foregrounds {
            styles.entry(role.clone()).or_default().foreground = Some(midpoint(*color));
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ThemeStyleLayer {
    pub palette: HashMap<String, TextStyle>,
    #[serde(default, skip_serializing_if = "TerminalBlends::is_empty")]
    pub terminal_blends: TerminalBlends,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub overrides: BTreeMap<String, TextStyle>,
}

/// Style sources shared by the active theme and its local previews.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ThemeStyleContext {
    #[serde(default, skip_serializing_if = "TerminalBlends::is_empty")]
    pub terminal_blends: TerminalBlends,
    pub git: HashMap<String, TextStyle>,
    pub external_diff: HashMap<String, TextStyle>,
}

impl ThemeStyleContext {
    pub fn is_empty(&self) -> bool {
        self.terminal_blends.is_empty() && self.git.is_empty() && self.external_diff.is_empty()
    }

    pub fn styles(
        &self,
        palette: HashMap<String, TextStyle>,
        overrides: Option<&BTreeMap<String, TextStyle>>,
    ) -> HashMap<String, TextStyle> {
        let mut styles = self.git.clone();
        styles.extend(palette);
        if let Some(overrides) = overrides {
            for (role, override_style) in overrides {
                let style = styles.entry(role.clone()).or_default();
                *style = std::mem::take(style).patch(override_style);
            }
        }
        styles.extend(self.external_diff.clone());
        styles
    }
}
