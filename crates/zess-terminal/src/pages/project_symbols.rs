use zess_git::{DiffSide, DiffTarget};
use zess_protocol::resource::ProjectSymbol;

use super::{multi_buffer::MultiBufferOutline, *};

pub(super) type ProjectDocument = (DiffSide, DiffTarget);
pub(super) type ProjectDocuments = MultiBufferOutline<ProjectDocument>;

impl ProjectDocuments {
    pub(super) fn request(&self, subscription_id: u64) -> ResourceRequest {
        ResourceRequest::ProjectSymbols {
            subscription_id,
            targets: self.buffer.documents().to_vec(),
        }
    }

    pub(super) fn symbol_path(&self, id: &str) -> Option<&str> {
        let (_, target) = self.document(id)?;
        Some(&target.path)
    }
}

impl Pages {
    pub(crate) fn open_project_symbols(&mut self, targets: Vec<(DiffSide, DiffTarget)>) {
        self.open_multi_buffer_outline("Project Diff", MultiBufferOutline::new(targets));
    }

    pub(crate) fn selected_project_symbol(
        &self,
    ) -> Option<(&(DiffSide, DiffTarget), SymbolSelection)> {
        self.stack
            .last()?
            .multi_buffer()?
            .selection(self.primary_item()?, self.subscription()?)
    }

    pub(super) fn receive_project_symbols(&mut self, symbols: Vec<ProjectSymbol>) {
        self.receive_multi_buffer_outline(
            symbols
                .into_iter()
                .map(|entry| ((entry.side, entry.target), entry.source, entry.symbol)),
        );
    }
}
