use super::*;
use zess_protocol::{
    DocumentRanges,
    resource::{ResultCursor, ResultLocations},
};
use zess_services::{LiveDocument, ResolvedPage, ResultDocumentTask, ResultSource};

pub(super) enum Results {
    Loading(ResultDocumentTask),
    Published(Vec<BufferId>),
}

impl Subscriptions {
    pub(in crate::editor) fn holds_result_document(&self, buffer: BufferId) -> bool {
        self.results
            .values()
            .any(|result| matches!(result, Results::Published(ids) if ids.contains(&buffer)))
    }

    fn publish_results(
        &mut self,
        request_id: u64,
        result: Result<(Vec<DocumentRanges>, Option<ResultCursor>)>,
    ) {
        let (outcome, next) = match result {
            Ok((documents, next)) => {
                let ids = documents.iter().map(|doc| doc.buffer_id).collect();
                self.results.insert(request_id, Results::Published(ids));
                (Ok(documents), next)
            }
            Err(error) => (Err(format!("{error:#}")), None),
        };
        self.updates
            .push(ResourcePublication::ordered(ResourceUpdate {
                kind: ResourceUpdateKind::ResultDocuments {
                    request_id,
                    outcome,
                    next,
                },
                document_scoped: false,
                subscription_id: request_id,
                generation: 0,
                output: PluginOutput::default(),
                cache: zess_protocol::resource::ResourceCacheUpdate::default(),
                document: None,
                metadata: None,
            }));
    }
}

impl Session {
    pub(super) fn resolve_results(&mut self, request_id: u64, locations: ResultLocations) {
        let live = self
            .buffers
            .iter()
            .filter_map(|(&buffer_id, buffer)| {
                let Buffer::Text(text) = buffer else {
                    return None;
                };
                let path = text.path()?;
                self.is_switchable_buffer(buffer_id).then(|| {
                    (
                        path.to_owned(),
                        LiveDocument {
                            buffer_id,
                            version: text.document_version(),
                            rope: text.rope().clone(),
                        },
                    )
                })
            })
            .collect();
        let task = self.services.borrow_mut().start_result_documents(
            locations,
            live,
            lsp::reference_range,
        );
        let resources = &mut self.client_state.resources;
        match task {
            Ok(task) => {
                resources.results.insert(request_id, Results::Loading(task));
            }
            Err(error) => resources.publish_results(request_id, Err(error)),
        }
    }

    pub(super) fn poll_results(&mut self) {
        let completed: Vec<_> = self
            .client_state
            .resources
            .results
            .iter()
            .filter_map(|(&id, result)| {
                let Results::Loading(task) = result else {
                    return None;
                };
                Some((id, task.poll()?))
            })
            .collect();
        for (id, result) in completed {
            self.client_state.resources.results.remove(&id);
            let page = result.and_then(|page| self.open_result_documents(page));
            self.client_state.resources.publish_results(id, page);
        }
    }

    fn open_result_documents(
        &mut self,
        page: ResolvedPage,
    ) -> Result<(Vec<DocumentRanges>, Option<ResultCursor>)> {
        // Validate the entire page before installing any new buffers.
        let mut watches = HashMap::new();
        for document in &page.documents {
            let path = &document.path;
            let current = self.workspace_document_at(path);
            match &document.source {
                ResultSource::Live { buffer_id, version } => {
                    anyhow::ensure!(
                        current == Some(*buffer_id)
                            && self
                                .document(*buffer_id)
                                .is_some_and(|text| text.document_version() == *version),
                        "{} changed while resolving results",
                        path.display()
                    );
                }
                ResultSource::File(contents) => {
                    if let Some(id) = current {
                        anyhow::ensure!(
                            self.document(id)
                                .is_some_and(|text| text.rope() == contents),
                            "{} changed while resolving results",
                            path.display()
                        );
                    } else {
                        let watch = FileWatch::after_read(path, &mut self.services.borrow_mut())?;
                        watches.insert(path.clone(), watch);
                    }
                }
            }
        }
        let documents = page
            .documents
            .into_iter()
            .map(|document| {
                let path = document.path;
                let buffer_id = if let Some(id) = self.workspace_document_at(&path) {
                    id
                } else {
                    let ResultSource::File(contents) = document.source else {
                        unreachable!("live documents were validated before publication")
                    };
                    let text = TextBuffer::from_saved_file(
                        &path,
                        path.clone(),
                        contents,
                        self.services.borrow().file_system(),
                        self.syntax_provider.clone(),
                    );
                    let version = text.document_version();
                    let watch = watches
                        .remove(&path)
                        .expect("each new file acquired a watch during validation");
                    let id = self.register_file_buffer(text, watch);
                    self.result_documents.insert(id, version);
                    self.client_state.resources.workspace_changed = true;
                    id
                };
                let text = self
                    .document(buffer_id)
                    .expect("result buffers are open text documents");
                DocumentRanges {
                    buffer_id,
                    version: text.document_version(),
                    modified_before_edit: text.modified(),
                    ranges: document.ranges,
                }
            })
            .collect();
        Ok((documents, page.next))
    }

    pub(super) fn release_results(&mut self, request_id: u64) {
        let resources = &mut self.client_state.resources;
        resources.results.remove(&request_id);
        resources.updates.retain(|publication| !matches!(
            publication.update.kind, ResourceUpdateKind::ResultDocuments { request_id: id, .. } if id == request_id
        ));
        self.release_unused_result_documents();
    }

    pub(super) fn release_unused_result_documents(&mut self) {
        if self.result_documents.is_empty() {
            return;
        }
        let workspace = self.projected_client_workspace();
        for (id, version) in std::mem::take(&mut self.result_documents) {
            // Once opened normally or edited, this document and its history
            // belong to the workspace even after the results page is closed.
            if workspace.buffers.contains(&id)
                || self.client_state.views.references_buffer(id)
                || self
                    .document(id)
                    .is_none_or(|text| text.modified() || text.document_version() != version)
            {
                continue;
            }
            if self.client_state.stack_documents.contains(&id)
                || self.client_state.resources.holds_result_document(id)
                || self.retained_by_other_client(id)
            {
                self.result_documents.insert(id, version);
                continue;
            }
            self.remove_file_watch(id);
            self.buffers.remove(&id);
            self.client_state.resources.workspace_changed = true;
        }
    }
}
