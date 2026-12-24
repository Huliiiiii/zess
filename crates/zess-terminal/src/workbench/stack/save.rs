use super::*;

pub(super) struct PendingSave {
    ids: Vec<u64>,
    close: bool,
    buffers: BTreeSet<u64>,
    models: BTreeSet<PageId>,
    documents: BTreeMap<u64, u64>,
    pages: BTreeSet<PageId>,
    failed: bool,
}

impl Workbench {
    pub(in crate::workbench) fn save_targets<'a>(
        &self,
        layers: impl Iterator<Item = &'a Layer>,
        state: &SessionSnapshot,
    ) -> (BTreeMap<u64, bool>, BTreeMap<PageId, bool>) {
        let mut documents = BTreeMap::new();
        let mut pages = BTreeMap::new();
        for layer in layers {
            if let LayerContent::Page(position) = &layer.content {
                let model = position.model_id();
                pages
                    .entry(model)
                    .or_insert_with(|| self.pages.modified(model));
            }
            for &id in layer.content.document_ids() {
                documents.entry(id).or_insert_with(|| {
                    self.documents.modified(id).unwrap_or_else(|| {
                        state
                            .buffers
                            .iter()
                            .any(|buffer| buffer.id == id && buffer.modified)
                    })
                });
            }
        }
        (documents, pages)
    }

    pub(super) fn check_removal(
        &self,
        ids: &[u64],
        force: bool,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<()> {
        let ids: BTreeSet<_> = ids.iter().copied().collect();
        let layers = self.stack.layers.values().flatten();
        let (documents, pages) = self.save_targets(
            layers.clone().filter(|layer| ids.contains(&layer.id)),
            state,
        );
        let (remaining_docs, remaining_pages) =
            self.save_targets(layers.filter(|layer| !ids.contains(&layer.id)), state);
        let mut dirty = documents.into_iter().filter_map(|(id, modified)| {
            (modified && !remaining_docs.contains_key(&id)).then_some(id)
        });
        if force {
            for buffer_id in dirty {
                effects.push(Effect::Command(CommandAction::DiscardDocument {
                    buffer_id,
                }));
            }
        } else {
            let unsaved = dirty.next().is_some()
                || pages
                    .into_iter()
                    .any(|(id, modified)| modified && !remaining_pages.contains_key(&id));
            ensure!(
                !unsaved,
                "Unsaved changes. Save or force close the selected layers."
            );
        }
        Ok(())
    }

    pub(super) fn save_layer_as(&mut self, id: u64, path: Option<String>) -> Result<()> {
        let layer = self
            .stack
            .layers
            .values()
            .flatten()
            .find(|layer| layer.id == id);
        let Some(Layer {
            content: LayerContent::Document { buffer_id, .. },
            ..
        }) = layer
        else {
            anyhow::bail!("The document layer is no longer available.");
        };
        let buffer_id = *buffer_id;
        ensure!(
            !self.documents.is_reloading(buffer_id),
            "Document {buffer_id} is reloading."
        );
        self.documents
            .save(buffer_id, path, Some(CloseTarget::Layer(id)))?;
        Ok(())
    }

    pub(in crate::workbench) fn close_saved_layer(
        &mut self,
        buffer: u64,
        id: u64,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<()> {
        self.capture_stacks();
        let still_open = self.stack.layers.values().flatten().any(|layer| {
            layer.id == id && matches!(layer.content, LayerContent::Document { buffer_id, .. } if buffer_id == buffer)
        });
        if still_open {
            self.remove_layers(&[id], false, state, effects)?;
        }
        Ok(())
    }

    pub(super) fn save_layers(
        &mut self,
        ids: Vec<u64>,
        close: bool,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        ensure!(
            self.stack.saving.is_none(),
            "A stack save is already in progress."
        );
        let selected: BTreeSet<_> = ids.iter().copied().collect();
        let layers = self
            .stack
            .layers
            .values()
            .flatten()
            .filter(|layer| selected.contains(&layer.id));
        let (buffers, models) = self.save_targets(layers, state);
        for &buffer_id in buffers.keys() {
            ensure!(
                self.documents.contains(buffer_id),
                "Document {buffer_id} is loading."
            );
        }
        let mut documents = BTreeMap::new();
        for (&buffer_id, &modified) in &buffers {
            if modified {
                ensure!(
                    !self.documents.is_reloading(buffer_id),
                    "Document {buffer_id} is reloading."
                );
                let sequence = self.documents.save(buffer_id, None, None)?;
                documents.insert(buffer_id, sequence);
            }
        }

        let mut pages = BTreeSet::new();
        for (&model, &modified) in &models {
            if modified {
                pages.insert(model);
                effects.push(Effect::Command(CommandAction::SavePage { model }));
            }
        }

        self.stack.saving = Some(PendingSave {
            ids,
            close,
            buffers: buffers.into_keys().collect(),
            models: models.into_keys().collect(),
            documents,
            pages,
            failed: false,
        });
        self.finish_stack_save(state, effects)
    }

    pub(in crate::workbench) fn stack_document_saved(&mut self, buffer_id: u64, sequence: u64) {
        if let Some(save) = &mut self.stack.saving
            && save.documents.get(&buffer_id) == Some(&sequence)
        {
            save.documents.remove(&buffer_id);
        }
    }

    pub(crate) fn stack_page_saved(&mut self, model: PageId, success: bool) {
        if let Some(save) = &mut self.stack.saving
            && save.pages.remove(&model)
        {
            if success {
                self.pages.mark_stack_page_saved(model);
            } else {
                save.failed = true;
            }
        }
    }

    pub(crate) fn finish_stack_save(
        &mut self,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<()> {
        let Some(save) = &mut self.stack.saving else {
            return Ok(());
        };
        // Successful receipts have already removed their sequence. A missing request
        // here means the queue failed, entered conflict recovery or lost the replica.
        save.documents.retain(|&buffer, sequence| {
            let pending = self.documents.save_pending(buffer, *sequence);
            save.failed |= !pending;
            pending
        });
        if !save.documents.is_empty() || !save.pages.is_empty() {
            return Ok(());
        }

        let save = self
            .stack
            .saving
            .take()
            .expect("the batch remains active until its last receipt");
        if !save.close || save.failed {
            return Ok(());
        }

        self.capture_stacks();
        let selected: BTreeSet<_> = save.ids.iter().copied().collect();
        let layers = self
            .stack
            .layers
            .values()
            .flatten()
            .filter(|layer| selected.contains(&layer.id));
        let all_present = layers.clone().count() == selected.len();
        let (buffers, models) = self.save_targets(layers, state);
        let saved = all_present
            && buffers.keys().eq(&save.buffers)
            && models.keys().eq(&save.models)
            && !buffers
                .values()
                .chain(models.values())
                .any(|&modified| modified);
        if saved {
            self.remove_layers(&save.ids, false, state, effects)?;
        } else {
            effects.push(Effect::Notice(
                "Layers changed during save. No layers were closed.".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
