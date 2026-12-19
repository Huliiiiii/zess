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
            let buffers = match &layer.content {
                LayerContent::Document { buffer_id, .. } => std::slice::from_ref(buffer_id),
                LayerContent::ProjectDiff { buffer_ids, .. } => buffer_ids.as_slice(),
                LayerContent::Page(position) => {
                    let model = position.model_id();
                    pages
                        .entry(model)
                        .or_insert_with(|| self.pages.modified(model));
                    continue;
                }
                LayerContent::Manager(_) | LayerContent::GitSidebar { .. } => continue,
            };

            for &id in buffers {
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
        self.documents.save_and_close_layer(buffer_id, path, id)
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
mod tests {
    use super::*;
    use zess_protocol::document::{DocumentRequest, DocumentSnapshot};

    fn mixed_stack() -> (Workbench, SessionSnapshot, Vec<u64>) {
        let mut workbench = Workbench {
            panes: Some(DocumentPanes::new(1, 7)),
            ..Default::default()
        };
        let mut state = SessionSnapshot::default();
        for buffer_id in [7, 8] {
            state.workspace.buffers.push(buffer_id);
            state.buffers.push(zess_protocol::BufferSummary {
                id: buffer_id,
                kind: BufferKind::Text { path: None },
                modified: true,
                definition_supported: false,
                diagnostics: None,
            });
            workbench.documents.open(buffer_id);
            workbench.documents.mark_subscribed(buffer_id);
            workbench
                .documents
                .receive(DocumentEvent::Snapshot(DocumentSnapshot {
                    buffer_id,
                    version: 1,
                    text: "before".into(),
                    modified: true,
                    language: None,
                    path: None,
                    readonly: false,
                    history: zess_protocol::document::DocumentHistory::default(),
                }));
        }
        let text = workbench.stack.push(
            1,
            LayerContent::Document {
                buffer_id: 7,
                position: None,
            },
        );
        let diff = workbench.stack.push(
            1,
            LayerContent::ProjectDiff {
                buffer_ids: vec![7, 8],
                position: zess_protocol::workspace_view::ProjectPosition::default(),
            },
        );
        workbench.stack.push(
            1,
            LayerContent::Document {
                buffer_id: 7,
                position: None,
            },
        );
        (workbench, state, vec![text, diff])
    }

    const fn saved(buffer_id: u64) -> DocumentEvent {
        DocumentEvent::Saved {
            buffer_id,
            sequence: 1,
            version: 1,
        }
    }

    #[test]
    fn write_quit_saves_a_clean_document_and_closes_only_the_original_layer() {
        for path in [None, Some("copy.txt".to_owned())] {
            let (mut workbench, state, ids) = mixed_stack();
            workbench
                .save_layers(vec![ids[0]], false, &state, &mut Vec::new())
                .unwrap();
            workbench.documents.requests();
            workbench.apply_document(saved(7), &state).unwrap();
            assert_eq!(workbench.documents.modified(7), Some(false));

            let top = workbench.stack_top(1);
            workbench.save_layer_as(ids[0], path.clone()).unwrap();
            assert_eq!(
                workbench.documents.requests(),
                [DocumentRequest::Save {
                    buffer_id: 7,
                    sequence: 2,
                    version: 1,
                    path,
                }]
            );
            assert_eq!(workbench.stack.layers[&1].len(), 3);
            workbench
                .apply_document(
                    DocumentEvent::Saved {
                        buffer_id: 7,
                        sequence: 2,
                        version: 1,
                    },
                    &state,
                )
                .unwrap();
            assert_eq!(workbench.stack.layers[&1].len(), 2);
            assert_eq!(workbench.stack_top(1), top);
            assert!(workbench.stack_layer_view(ids[0]).is_none());
        }
    }

    #[test]
    fn overlapping_layers_save_each_document_once_and_close_together() {
        let (mut workbench, state, ids) = mixed_stack();
        let remaining = workbench.stack_top(1);
        workbench
            .save_layers(ids, true, &state, &mut Vec::new())
            .unwrap();
        assert_eq!(
            workbench.documents.requests(),
            [7, 8].map(|buffer_id| DocumentRequest::Save {
                buffer_id,
                sequence: 1,
                version: 1,
                path: None,
            })
        );
        workbench.apply_document(saved(8), &state).unwrap();
        assert_eq!(workbench.stack.layers[&1].len(), 3);
        workbench.apply_document(saved(7), &state).unwrap();
        assert!(workbench.documents.requests().is_empty());
        assert_eq!(workbench.stack.layers[&1].len(), 1);
        assert_eq!(workbench.stack_top(1), remaining);
    }

    #[test]
    fn editing_a_saved_document_while_another_is_pending_keeps_all_layers() {
        let (mut workbench, state, ids) = mixed_stack();
        workbench
            .save_layers(ids, true, &state, &mut Vec::new())
            .unwrap();
        workbench.documents.requests();
        workbench.apply_document(saved(7), &state).unwrap();
        workbench
            .documents
            .execute(7, 1, TextCommand::Append)
            .unwrap();
        assert!(workbench.documents.input(7, 1, "x").unwrap().changed);
        workbench.apply_document(saved(8), &state).unwrap();
        assert_eq!(workbench.stack.layers[&1].len(), 3);
        assert_eq!(workbench.documents.modified(7), Some(true));
    }

    #[test]
    fn a_failed_save_keeps_all_layers_and_retry_writes_only_the_unsaved_document() {
        let (mut workbench, state, ids) = mixed_stack();
        workbench
            .save_layers(ids.clone(), true, &state, &mut Vec::new())
            .unwrap();
        workbench.documents.requests();
        workbench.apply_document(saved(7), &state).unwrap();
        workbench
            .apply_document(
                DocumentEvent::Failed {
                    buffer_id: 8,
                    sequence: 1,
                    error: zess_error::ErrorReport {
                        message: "write failed".into(),
                        source: None,
                    },
                },
                &state,
            )
            .unwrap();
        assert_eq!(workbench.stack.layers[&1].len(), 3);
        workbench
            .save_layers(ids, true, &state, &mut Vec::new())
            .unwrap();
        assert_eq!(
            workbench.documents.requests(),
            [DocumentRequest::Save {
                buffer_id: 8,
                sequence: 2,
                version: 1,
                path: None,
            }]
        );
    }

    fn stack_with_script_page() -> (Workbench, SessionSnapshot, u64, PageId) {
        let (mut workbench, state, _) = mixed_stack();
        workbench.pages.open("scripted", Value::Null);
        let subscription_id = workbench.pages.subscription().unwrap();
        workbench.pages.apply(ResourceUpdate {
            cache: zess_protocol::resource::ResourceCacheUpdate::default(),
            kind: ResourceUpdateKind::Page,
            subscription_id,
            generation: 0,
            document_scoped: false,
            metadata: None,
            document: None,
            patch_revision: None,
            output: zess_plugin::PluginOutput {
                modified: Some(true),
                ..Default::default()
            },
        });
        let position = workbench.pages.stack_positions().pop().unwrap();
        let model = position.model_id();
        let id = workbench
            .stack
            .push(1, LayerContent::Page(Box::new(position)));
        workbench.pages.suspend();
        workbench.stack.push(
            1,
            LayerContent::Document {
                buffer_id: 7,
                position: None,
            },
        );

        (workbench, state, id, model)
    }

    #[test]
    fn force_closing_the_entire_stack_exits_with_only_its_dirty_targets() {
        let (mut workbench, mut state, _, model) = stack_with_script_page();
        let mut unrelated = state.buffers[0].clone();
        unrelated.id = 9;
        state.buffers.push(unrelated);
        state.workspace.buffers.push(9);

        let ids = workbench.stack.layers[&1]
            .iter()
            .map(|layer| layer.id)
            .collect::<Vec<_>>();
        let mut effects = Vec::new();
        workbench
            .remove_layers(&ids, true, &state, &mut effects)
            .unwrap();
        assert!(
            matches!(effects.as_slice(), [Effect::Command(CommandAction::ForceClientExit { buffers, models })] if buffers == &[7, 8] && models == &[model])
        );
    }

    #[test]
    fn a_covered_script_page_can_close_after_its_model_is_saved() {
        let (mut workbench, state, id, model) = stack_with_script_page();
        let mut effects = Vec::new();
        workbench
            .save_layers(vec![id], true, &state, &mut effects)
            .unwrap();
        assert!(
            matches!(effects.as_slice(), [Effect::Command(CommandAction::SavePage { model: saved })] if *saved == model)
        );
        assert_eq!(workbench.stack_layer_view(id), Some(1));
        workbench.stack_page_saved(model, true);
        workbench.finish_stack_save(&state, &mut effects).unwrap();
        assert!(workbench.stack_layer_view(id).is_none());
    }

    #[test]
    fn undo_waits_for_an_in_flight_discard_before_restoring_the_layer() {
        let (mut workbench, state, ids) = mixed_stack();
        let mut effects = Vec::new();
        workbench
            .remove_layers(&ids, true, &state, &mut effects)
            .unwrap();
        workbench.documents.reload_submitted(8);
        assert!(workbench.undo_stack(&state, &mut effects).is_err());
        assert!(workbench.stack_layer_view(ids[1]).is_none());

        workbench.scratch_discard_result(8);
        workbench.undo_stack(&state, &mut effects).unwrap();
        assert!(!workbench.stack_documents().contains(&8));
    }

    #[test]
    fn reopening_a_document_cancels_a_queued_discard_before_the_next_edit() {
        use crate::client_commands::{ClientCommands, OperationCompletion};
        use zess_protocol::{ClientMessage, resource::ResourceRequest};

        let (mut workbench, state, ids) = mixed_stack();
        let mut commands = ClientCommands::new();
        let mut effects = Vec::new();
        workbench
            .remove_layers(&ids, true, &state, &mut effects)
            .unwrap();
        let Some(Effect::Command(action @ CommandAction::DiscardDocument { buffer_id: 8 })) =
            effects.pop()
        else {
            panic!("removing the last diff entry should request a discard");
        };
        let completion = OperationCompletion::for_action(&action);
        commands.enqueue(action, completion);
        commands.update_stack_documents(&mut workbench);
        assert!(!commands.is_idle());

        workbench.document_opened(1, 8, &state);
        let Some(ClientMessage::Resource {
            request: ResourceRequest::StackDocuments { buffers },
        }) = commands.update_stack_documents(&mut workbench)
        else {
            panic!("reopening the document should register its editing entry");
        };
        assert_eq!(buffers, [7, 8]);
        assert!(commands.is_idle());
        workbench
            .documents
            .execute(8, 1, TextCommand::Append)
            .unwrap();
        assert!(workbench.documents.input(8, 1, "x").unwrap().changed);
    }

    #[test]
    fn forced_removal_discards_only_documents_without_another_local_entry() {
        let (workbench, state, ids) = mixed_stack();
        let mut effects = Vec::new();
        workbench
            .check_removal(&ids[..1], false, &state, &mut effects)
            .unwrap();
        assert!(
            workbench
                .check_removal(&ids, false, &state, &mut effects)
                .is_err()
        );
        assert!(effects.is_empty());
        workbench
            .check_removal(&ids, true, &state, &mut effects)
            .unwrap();
        assert!(matches!(
            effects.as_slice(),
            [Effect::Command(CommandAction::DiscardDocument {
                buffer_id: 8
            })]
        ));
    }
}
