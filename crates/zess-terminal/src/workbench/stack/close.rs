use super::*;

#[cfg(test)]
mod tests;

pub(super) enum Removal<'a> {
    CachePage,
    Close,
    Force(&'a mut Vec<Effect>),
}

enum LayerDisposition {
    Stay,
    Move,
    Remove,
}

#[derive(Default)]
struct PaneContents {
    documents: BTreeSet<u64>,
    models: BTreeSet<PageId>,
    preview_views: Vec<u64>,
}

impl Workbench {
    pub(in crate::workbench) fn close_active_pane(
        &mut self,
        state: &SessionSnapshot,
    ) -> Result<()> {
        let panes = self.panes.as_ref().context("no active pane")?;
        ensure!(panes.panes().len() > 1, "Cannot close the last pane.");
        self.close_panes(&[panes.active().view_id], state)
    }

    pub(in crate::workbench) fn close_other_panes(
        &mut self,
        state: &SessionSnapshot,
    ) -> Result<()> {
        let panes = self.panes.as_ref().context("no active pane")?;
        let others = panes
            .panes()
            .into_iter()
            .map(|pane| pane.view_id)
            .filter(|&view| view != panes.active().view_id)
            .collect::<Vec<_>>();
        self.close_panes(&others, state)
    }

    fn close_panes(&mut self, views: &[u64], state: &SessionSnapshot) -> Result<()> {
        if views.is_empty() {
            return Ok(());
        }
        self.capture_stacks();
        let ids = views
            .iter()
            .flat_map(|view| &self.stack.layers[view])
            .map(|layer| layer.id)
            .collect::<Vec<_>>();
        self.detach_layers(&ids, state, Removal::Close)
    }

    pub(super) fn check_removal(
        &self,
        ids: &[u64],
        state: &SessionSnapshot,
        removal: Removal<'_>,
    ) -> Result<Vec<u64>> {
        if matches!(removal, Removal::CachePage) && !self.pages.has_multi_buffer_outline() {
            return Ok(Vec::new());
        }
        let closing = self.closing_contents(|_, id| {
            if ids.contains(&id) {
                LayerDisposition::Remove
            } else {
                LayerDisposition::Stay
            }
        });
        if let Removal::Force(effects) = removal {
            // A forced layer removal only discards documents targeted by that command.
            let targeted = self
                .stack
                .layers
                .values()
                .flatten()
                .filter(|layer| ids.contains(&layer.id))
                .flat_map(|layer| layer.content.document_ids())
                .copied()
                .collect::<BTreeSet<_>>();
            for &buffer_id in closing.documents.intersection(&targeted) {
                if self.document_modified(buffer_id, state) {
                    effects.push(Effect::Command(CommandAction::DiscardDocument {
                        buffer_id,
                    }));
                }
            }
            Ok(closing.preview_views)
        } else {
            self.check_unsaved(closing, state)
        }
    }

    pub(super) fn check_stack_move(
        &self,
        state: &SessionSnapshot,
        moving: impl Fn(u64, u64) -> bool,
    ) -> Result<Vec<u64>> {
        let closing = self.closing_contents(|view, id| {
            if moving(view, id) {
                LayerDisposition::Move
            } else {
                LayerDisposition::Stay
            }
        });
        self.check_unsaved(closing, state)
    }

    fn closing_contents(&self, disposition: impl Fn(u64, u64) -> LayerDisposition) -> PaneContents {
        let mut closing = PaneContents::default();
        let mut retained = PaneContents::default();
        for (&view, layers) in &self.stack.layers {
            let mut close_pane = true;
            let mut pages_to_close = BTreeMap::new();
            for layer in layers {
                let disposition = disposition(view, layer.id);
                if matches!(disposition, LayerDisposition::Stay) {
                    close_pane = false;
                }
                let remove = matches!(disposition, LayerDisposition::Remove);
                if let LayerContent::Page(page) = &layer.content {
                    pages_to_close.extend(page.positions().map(|p| (p.page_id, remove)));
                }
                let contents = if remove { &mut closing } else { &mut retained };
                self.collect_layer_documents(layer, &mut contents.documents);
            }

            // Child tabs follow their layer. Cached pages and root tabs follow the pane.
            if let Some(pages) = self.pane_pages(view) {
                for (page, preview) in pages.pane_editors() {
                    let contents = if pages_to_close
                        .get(&page.page_id)
                        .copied()
                        .unwrap_or(close_pane)
                    {
                        &mut closing
                    } else {
                        &mut retained
                    };
                    contents.models.insert(page.model_id());
                    if let Some(pane) = preview {
                        contents.documents.insert(pane.buffer_id);
                        contents.preview_views.push(pane.view_id);
                    }
                }
            }
        }
        closing
            .documents
            .retain(|id| !retained.documents.contains(id));
        closing.models.retain(|id| !retained.models.contains(id));
        closing
    }

    fn check_unsaved(&self, closing: PaneContents, state: &SessionSnapshot) -> Result<Vec<u64>> {
        let unsaved = closing
            .documents
            .iter()
            .any(|&id| self.document_modified(id, state))
            || closing.models.iter().any(|&id| self.pages.modified(id));
        ensure!(!unsaved, "Save unsaved changes before closing these views.");

        Ok(closing.preview_views)
    }

    pub(super) fn release_preview_views(&mut self, previews: Vec<u64>) {
        for view in previews {
            self.documents.remove_view(view);
            self.initial_lines.retain(|(_, key), _| *key != view);
        }
    }
}
