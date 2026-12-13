use std::collections::HashMap;
use std::hash::Hash;

use zess_plugin::{MultiBuffer, MultiBufferPosition, OutlineSymbol, SymbolSourceFingerprint};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct SymbolSelection {
    pub(crate) subscription: u64,
    pub(crate) position: MultiBufferPosition,
    pub(crate) source: SymbolSourceFingerprint,
}

#[derive(Clone)]
pub(super) struct MultiBufferOutline<D> {
    pub(super) buffer: MultiBuffer<D>,
    positions: HashMap<String, (MultiBufferPosition, SymbolSourceFingerprint)>,
}

impl<D: Eq + Hash> MultiBufferOutline<D> {
    pub(super) fn new(documents: Vec<D>) -> Self {
        Self {
            buffer: MultiBuffer::new(documents),
            positions: HashMap::new(),
        }
    }

    pub(super) fn outline(
        &mut self,
        symbols: impl IntoIterator<Item = (D, SymbolSourceFingerprint, OutlineSymbol)>,
    ) -> Vec<OutlineSymbol> {
        let indices = self
            .buffer
            .documents()
            .iter()
            .enumerate()
            .map(|(index, document)| (document, index))
            .collect::<HashMap<_, _>>();
        self.positions.clear();
        symbols
            .into_iter()
            .filter_map(|(document, source, mut symbol)| {
                let &document = indices.get(&document)?;
                symbol.id = format!("{document}:{}", symbol.id);
                let position = MultiBufferPosition {
                    document,
                    line: symbol.line,
                    column: symbol.column,
                };
                self.positions.insert(symbol.id.clone(), (position, source));
                Some(symbol)
            })
            .collect()
    }

    pub(super) fn document(&self, id: &str) -> Option<&D> {
        self.buffer.resolve(self.positions.get(id)?.0)
    }

    pub(super) fn selection(&self, id: &str, subscription: u64) -> Option<(&D, SymbolSelection)> {
        let &(position, source) = self.positions.get(id)?;
        Some((
            self.buffer.resolve(position)?,
            SymbolSelection {
                subscription,
                position,
                source,
            },
        ))
    }
}
