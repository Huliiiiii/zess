use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use zess_plugin::BufferId;
use zess_protocol::{
    ClientActionKind, RestartWorkspace,
    restart::RestartDocument,
    workspace_view::{LayerContent, PagePosition, WorkspaceView, pages::PageTabPosition},
};
use zess_text::TextBuffer;

use super::{Buffer, Session, files::FileWatch};

impl Session {
    pub(crate) fn restart_workspace(
        &self,
        view: Option<&WorkspaceView>,
        force: bool,
    ) -> Result<RestartWorkspace> {
        ensure!(
            force || !self.has_non_document_changes(),
            "Save, publish or discard pending changes that cannot be restored before restarting, or use --force to discard them"
        );
        let mut workspace = self.projected_client_workspace();
        let mut view = view.cloned();
        if let Some(view) = &mut view {
            view.draft = None;
            view.review_drafts.clear();
            view.modified_models.clear();
            view.page_document = None;
            view.page_document_position = None;
            for layers in view.stacks.values_mut() {
                layers.retain(|layer| {
                    !matches!(
                        layer.content,
                        LayerContent::Draft { .. }
                            | LayerContent::PageDocument { .. }
                            | LayerContent::Results { .. }
                            | LayerContent::ProjectEdits { .. }
                    )
                });
            }
        }

        let mut documents = BTreeMap::new();
        let stacked = view.iter().flat_map(WorkspaceView::stack_documents);
        let listed: BTreeSet<_> = workspace.buffers.iter().copied().chain(stacked).collect();
        for (&buffer_id, buffer) in &self.buffers {
            let Buffer::Text(text) = buffer else {
                continue;
            };
            let preserve_edits = !force && text.modified();
            if !preserve_edits && !listed.contains(&buffer_id) {
                continue;
            }
            if !self.is_switchable_buffer(buffer_id) {
                ensure!(
                    !preserve_edits,
                    "Save or discard changes in the private document before restarting, or use --force to discard them"
                );
                continue;
            }
            if force
                && !text.has_saved_file_snapshot()
                && (text.path().is_some() || text.modified())
            {
                continue;
            }
            ensure!(
                text.path().is_none_or(|path| path.to_str().is_some()),
                "Cannot restart because a document path is not valid UTF-8"
            );
            let document = if preserve_edits {
                workspace.apply(&ClientActionKind::Open { buffer_id });
                RestartDocument::Modified(text.restart_draft())
            } else if let Some(path) = text.path()
                && !text.has_saved_file_snapshot()
            {
                RestartDocument::New {
                    path: path.to_owned(),
                }
            } else {
                RestartDocument::Clean(text.path().map(std::path::Path::to_owned))
            };
            documents.insert(buffer_id, document);
        }

        Ok(RestartWorkspace {
            documents,
            workspace,
            view,
        })
    }

    pub(crate) fn restore_workspace(
        &mut self,
        restart: RestartWorkspace,
    ) -> Result<Option<WorkspaceView>> {
        let initial = self
            .client_state
            .client_workspace
            .current
            .context("missing initial document")?;
        let mut scratch = Some(initial);
        let mut ids = BTreeMap::new();
        for (id, document) in restart.documents {
            let buffer = match document {
                RestartDocument::Clean(Some(path)) => {
                    let buffer = self
                        .load_file(&path)
                        .with_context(|| format!("restore {}", path.display()))?;
                    ensure!(
                        self.document(buffer)
                            .is_some_and(TextBuffer::has_saved_file_snapshot),
                        "Cannot restore missing file {}",
                        path.display()
                    );
                    buffer
                }
                RestartDocument::Clean(None) => {
                    scratch.take().unwrap_or_else(|| self.add_scratch_buffer())
                }
                RestartDocument::New { path } => {
                    let watch = FileWatch::new(&path, &mut self.services.borrow_mut())?;
                    let text = TextBuffer::new_with_path_and_capabilities(
                        "",
                        &path,
                        self.services.borrow().file_system(),
                        self.syntax_provider.clone(),
                    );
                    self.register_file_buffer(text, watch)
                }
                RestartDocument::Modified(draft) => {
                    let text = TextBuffer::from_restart_draft(
                        draft,
                        self.services.borrow().file_system(),
                        self.syntax_provider.clone(),
                    );
                    let buffer = self.add_buffer(Buffer::Text(text));
                    self.rebind_file_watch(buffer)?;
                    buffer
                }
            };
            ids.insert(id, buffer);
        }

        let mut seen = BTreeSet::new();
        let buffers: Vec<_> = restart
            .workspace
            .buffers
            .iter()
            .filter_map(|id| ids.get(id).copied())
            .filter(|&id| seen.insert(id))
            .collect();
        let current = restart
            .workspace
            .current
            .and_then(|id| ids.get(&id).copied())
            .or_else(|| buffers.first().copied())
            .unwrap_or(initial);
        if !buffers.is_empty() {
            self.client_state.client_workspace.buffers = buffers;
        }
        if initial != current {
            let text = self
                .buffers
                .get_mut(&current)
                .and_then(Buffer::text)
                .context("restored document is missing")?;
            self.client_state.replace_scratch(initial, current, text);
            if scratch.is_some() {
                self.forget_workspace_buffer(initial, current);
            }
            self.remember_text();
        }
        Ok(restart.view.map(|mut view| {
            restore_view(&mut view, &ids, current);
            view
        }))
    }
}

type BufferMap = BTreeMap<BufferId, BufferId>;

fn restore_view(view: &mut WorkspaceView, ids: &BufferMap, current: BufferId) {
    if let Some(panes) = &mut view.text_panes {
        for pane in panes.panes() {
            let buffer = ids.get(&pane.buffer_id).copied().unwrap_or(current);
            panes.set_buffer(pane.view_id, buffer);
        }
    }
    for layers in view.stacks.values_mut() {
        layers.retain_mut(|layer| match &mut layer.content {
            LayerContent::Document { buffer_id, .. } => {
                let Some(&new) = ids.get(buffer_id) else {
                    return false;
                };
                *buffer_id = new;
                true
            }
            LayerContent::Page(page) => {
                restore_page(page, ids);
                true
            }
            LayerContent::ProjectDiff {
                buffer_ids,
                position,
            } => {
                *buffer_ids = buffer_ids
                    .iter()
                    .filter_map(|id| ids.get(id).copied())
                    .collect();
                position.documents = std::mem::take(&mut position.documents)
                    .into_iter()
                    .filter_map(|(old, position)| Some((*ids.get(&old)?, position)))
                    .collect();
                true
            }
            LayerContent::GitSidebar { .. } | LayerContent::Manager(_) => true,
            LayerContent::Draft { .. }
            | LayerContent::PageDocument { .. }
            | LayerContent::Results { .. }
            | LayerContent::ProjectEdits { .. } => false,
        });
    }
    for pane in &mut view.pages {
        for page in &mut pane.cached {
            restore_page(page, ids);
        }
        restore_tabs(&mut pane.inactive_tabs, ids);
    }
}

fn restore_page(page: &mut PagePosition, ids: &BufferMap) {
    page.source_buffer = page.source_buffer.and_then(|id| ids.get(&id).copied());
    restore_tabs(&mut page.inactive_tabs, ids);
}

fn restore_tabs(tabs: &mut [PageTabPosition], ids: &BufferMap) {
    for page in tabs.iter_mut().flat_map(|tab| &mut tab.stack) {
        restore_page(page, ids);
    }
}
