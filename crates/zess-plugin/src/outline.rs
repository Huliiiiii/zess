use zess_filter::Filter;
use zess_ui::{DisplayRow, tree_disclosure};

use crate::OutlineSymbol;

pub const OUTLINE: &str = "outline";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OutlineAction {
    Open,
    Toggle,
    Fold,
    Unfold,
}

impl OutlineAction {
    pub fn from_event(event: &str) -> Option<Self> {
        Some(match event {
            "open" => Self::Open,
            "toggle" => Self::Toggle,
            "fold" => Self::Fold,
            "unfold" => Self::Unfold,
            _ => return None,
        })
    }
}

pub fn outline_rows<'a>(
    symbols: impl IntoIterator<Item = &'a OutlineSymbol>,
    is_collapsed: impl Fn(&str) -> bool,
    filter: &Filter,
) -> Vec<DisplayRow> {
    outline_rows_with_paths(symbols, is_collapsed, filter, |_| None)
}

pub fn outline_rows_with_paths<'a>(
    symbols: impl IntoIterator<Item = &'a OutlineSymbol>,
    is_collapsed: impl Fn(&str) -> bool,
    filter: &Filter,
    path: impl Fn(&str) -> Option<&'a str>,
) -> Vec<DisplayRow> {
    let mut symbols = symbols.into_iter().peekable();
    let mut hidden_depth = None;
    let mut rows = Vec::new();
    while let Some(symbol) = symbols.next() {
        if hidden_depth.is_some_and(|depth| symbol.depth > depth) {
            continue;
        }
        let children = symbols.peek().is_some_and(|next| next.depth > symbol.depth);
        let folded = children && is_collapsed(&symbol.id);
        hidden_depth = folded.then_some(symbol.depth);
        let disclosure = if children {
            tree_disclosure(!folded)
        } else {
            "  "
        };
        let mut row = DisplayRow {
            id: symbol.id.clone(),
            style: "symbol".into(),
            depth: symbol.depth,
            ..DisplayRow::default()
        };
        if let Some(path) = path(&symbol.id) {
            row.text = format!(
                "{disclosure}{}:{}  {} {}",
                path.escape_debug(),
                symbol.line + 1,
                symbol.kind,
                symbol.name
            );
            if !filter.is_match(&row.text) {
                continue;
            }
            row.matches = filter.match_ranges(&row.text);
        } else {
            if !filter.is_match(&symbol.name) {
                continue;
            }
            row.text = format!("{disclosure}{} {}", symbol.kind, symbol.name);
        }
        rows.push(row);
    }
    rows
}
