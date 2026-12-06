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
        if filter.is_match(&symbol.name) {
            let disclosure = if children {
                tree_disclosure(!folded)
            } else {
                "  "
            };
            rows.push(DisplayRow {
                id: symbol.id.clone(),
                text: format!("{disclosure}{} {}", symbol.kind, symbol.name),
                style: "symbol".into(),
                depth: symbol.depth,
                ..DisplayRow::default()
            });
        }
    }
    rows
}
