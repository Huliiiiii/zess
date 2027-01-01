use serde::{Deserialize, Serialize};
use serde_json::Value;

mod style;
pub use style::{
    JUMP_LABEL_STYLE, MATCH_STYLE, SELECTION_MATCH_STYLE, SELECTION_STYLE, SelectionStyle,
    StyleAttribute, StyleColor, TerminalBlends, TextStyle, ThemeStyleContext, ThemeStyleLayer,
    WRAP_INDICATOR_STYLE,
};

mod ansi;
pub use ansi::AnsiText;

mod item_jump;
pub use item_jump::{ItemJump, JumpInput};

mod rows;
pub use rows::{
    RowStyle, align_row, clip_spans, fit, fit_matches, fitting_prefix, item_label, skip_columns,
    spans_width,
};

mod columns;
pub use columns::{ColumnAlignment, RowColumns, RowLayout};

mod viewport;
pub use viewport::{
    HalfPageScroll, ScrollDirection, ScrollMode, diff_width_inside_gutters, jump_cursor_offset,
    scroll_by_rows, scroll_limit_with_margin, scroll_margin, scroll_with_margin,
};

pub struct KeyLabel<'a>(pub &'a str);

impl std::fmt::Display for KeyLabel<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}]", self.0)
    }
}

pub const fn tree_disclosure(expanded: bool) -> &'static str {
    if expanded { "▾ " } else { "▸ " }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LabelHighlight {
    pub range: std::ops::Range<usize>,
    pub style: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DisplayRow {
    pub id: String,
    pub text: String,
    /// Byte ranges of matches in `text`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matches: Vec<std::ops::Range<usize>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highlight: Option<LabelHighlight>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prefix: Vec<Span>,
    #[serde(default)]
    pub cells: Vec<DisplayCell>,
    #[serde(default)]
    pub style: String,
    #[serde(default)]
    pub depth: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DisplayCell {
    pub spans: Vec<Span>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DisplayTab {
    pub label: String,
    pub command: String,
    pub active: bool,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Display {
    #[serde(default)]
    pub tabs: Vec<DisplayTab>,
    #[serde(default)]
    pub loading: bool,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub rows: Vec<DisplayRow>,
    /// Equal revisions identify unchanged rows within the same content source.
    #[serde(default)]
    pub rows_revision: Option<u64>,
    #[serde(default)]
    pub column_alignment: ColumnAlignment,
    #[serde(default)]
    pub right_inset: usize,
    #[serde(default)]
    pub header: String,
    #[serde(default)]
    pub status: Value,
    #[serde(default)]
    pub status_data: Value,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorShape {
    #[default]
    Block,
    Bar,
    Underline,
}

impl CursorShape {
    pub fn for_mode(mode: &str) -> Self {
        match mode {
            "insert" => Self::Bar,
            "select" => Self::Underline,
            _ => Self::Block,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseKind {
    Press,
    DoubleClick,
    Drag,
    Release,
    ScrollUp,
    ScrollDown,
}

#[derive(Serialize, Deserialize)]
pub struct MouseEvent {
    pub kind: MouseKind,
    pub column: u16,
    pub row: u16,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Frame {
    #[serde(default)]
    pub styles: std::collections::HashMap<String, TextStyle>,
    #[serde(default)]
    pub mouse_enabled: bool,
    pub width: u16,
    pub height: u16,
    pub rows: Vec<FrameRow>,
    pub cursor: Option<(u16, u16)>,
    #[serde(default)]
    pub cursor_shape: CursorShape,
    pub status: String,
    pub prompt: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FrameRow {
    pub spans: Vec<Span>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Span {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_style: Option<String>,
    pub text: String,
    #[serde(default)]
    pub style: String,
}
