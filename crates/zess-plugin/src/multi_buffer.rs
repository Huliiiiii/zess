use std::path::PathBuf;

use anyhow::Result;

/// A zero-based document index and a position local to that document.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct MultiBufferPosition {
    pub document: usize,
    pub line: usize,
    pub column: usize,
}

pub struct DocumentContent {
    pub text: String,
    pub language: Option<String>,
}

/// Documents in editor order, including sources whose text has not been loaded yet.
#[derive(Clone)]
pub struct MultiBuffer<D> {
    documents: Vec<D>,
}

impl<D> MultiBuffer<D> {
    pub const fn new(documents: Vec<D>) -> Self {
        Self { documents }
    }

    pub fn documents(&self) -> &[D] {
        &self.documents
    }

    pub fn documents_mut(&mut self) -> &mut [D] {
        &mut self.documents
    }

    pub fn resolve(&self, position: MultiBufferPosition) -> Option<&D> {
        self.documents.get(position.document)
    }

    /// Read available text documents one at a time in buffer order.
    pub fn into_contents(
        self,
        mut read: impl FnMut(&mut D) -> Result<Option<(PathBuf, DocumentContent)>>,
    ) -> impl Iterator<Item = Result<(D, PathBuf, DocumentContent)>> {
        self.documents.into_iter().filter_map(move |mut document| {
            read(&mut document)
                .transpose()
                .map(|result| result.map(|(path, content)| (document, path, content)))
        })
    }
}
