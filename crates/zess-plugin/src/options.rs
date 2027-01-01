use std::{collections::BTreeMap, time::Duration};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const DEFAULT_PREVIEW_DEBOUNCE: Duration = Duration::from_millis(150);
pub const DEFAULT_WRAP_INDICATOR: &str = "↪ ";

#[derive(Default, PartialEq)]
pub enum LineNumberStyle {
    #[default]
    Absolute,
    Relative,
}

impl LineNumberStyle {
    pub(crate) fn parse(value: &Value) -> Option<Self> {
        match value.as_str()? {
            "absolute" => Some(Self::Absolute),
            "relative" => Some(Self::Relative),
            _ => None,
        }
    }

    pub fn for_mode(options: Option<&Value>, mode: &str) -> Self {
        options
            .and_then(|options| options.get("line-number"))
            .and_then(|modes| modes.get(mode))
            .and_then(Self::parse)
            .unwrap_or_default()
    }
}

pub fn text_inlay_hints(kind: &str, options: Option<&Value>) -> bool {
    kind == "text"
        && options.and_then(|options| options.get("inlay-hints")) == Some(&Value::Bool(true))
}

pub fn text_soft_wrap(kind: &str, options: Option<&Value>) -> bool {
    kind == "text"
        && options.and_then(|options| options.get("soft-wrap")) != Some(&Value::Bool(false))
}

pub fn text_wrap_indicator<'a>(kind: &str, options: Option<&'a Value>) -> Option<&'a str> {
    if !text_soft_wrap(kind, options) {
        return None;
    }
    Some(
        options
            .and_then(|options| options.get("wrap-indicator"))
            .and_then(Value::as_str)
            .unwrap_or(DEFAULT_WRAP_INDICATOR),
    )
}

/// The data produced by configuration, independent of the script engine and its callbacks.
#[derive(Serialize, Deserialize)]
pub struct Configuration {
    pub editor: EditorOptions,
    pub on_client_exit: OnClientExit,
    pub theme: Option<String>,
    pub theme_overrides: BTreeMap<String, BTreeMap<String, zess_ui::TextStyle>>,
    pub bindings: crate::BindingCatalog,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OnClientExit {
    Keep,
    #[default]
    StopIfUnused,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DirectoryPage {
    #[default]
    Files,
    Git,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct EditorOptions {
    pub directory_page: DirectoryPage,
    pub mouse: bool,
    pub review_notifications: bool,
    pub scroll_lines: usize,
    pub preview_debounce: Duration,
}

impl Default for EditorOptions {
    fn default() -> Self {
        Self {
            directory_page: DirectoryPage::default(),
            mouse: true,
            review_notifications: true,
            scroll_lines: 3,
            preview_debounce: DEFAULT_PREVIEW_DEBOUNCE,
        }
    }
}
