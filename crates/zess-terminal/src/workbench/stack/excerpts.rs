use super::*;
use crate::workbench::excerpts::ExcerptView;
use zess_plugin::ProjectEditsCommand;
use zess_protocol::{
    DocumentRanges, ProjectHistoryDirection, ProjectTransaction,
    workspace_view::{
        ExcerptPosition, ProjectEditsPosition, ReferencePages, ResultSource, SearchPosition,
    },
};

impl Workbench {
    pub(in crate::workbench) fn excerpt_document(&self, id: u64) -> Option<DocumentPane> {
        let edits = self.stack.excerpts.get(&id)?;
        edits.ready().then(|| edits.active_document())
    }

    pub(in crate::workbench) fn sync_excerpts(&mut self) -> Result<()> {
        for edits in self.stack.excerpts.values_mut() {
            edits.sync(&mut self.documents)?;
        }
        if let Some(PromptTarget::SearchFilter(edit)) = &mut self.prompt
            && let Some(original) = &mut edit.original
        {
            original.sync(&mut self.documents)?;
        }
        Ok(())
    }

    pub(super) fn restore_excerpts(&mut self) -> Result<()> {
        let Some(panes) = &mut self.panes else {
            return Ok(());
        };
        for layer in self.stack.layers.values().flatten() {
            let std::collections::btree_map::Entry::Vacant(entry) =
                self.stack.excerpts.entry(layer.id)
            else {
                continue;
            };
            let view = match &layer.content {
                LayerContent::ProjectEdits {
                    transaction,
                    position,
                } => {
                    ExcerptView::new(panes.allocate_view(), transaction.clone(), position.clone())?
                }
                LayerContent::Results {
                    source,
                    documents,
                    position,
                } => ExcerptView::results(
                    panes.allocate_view(),
                    source.clone(),
                    documents.clone(),
                    position.clone(),
                )?,
                _ => continue,
            };
            for &buffer in layer.content.document_ids() {
                self.documents.open(buffer);
            }
            entry.insert(view);
        }
        self.sync_excerpts()
    }

    pub(in crate::workbench) fn split_excerpts(&mut self, source: u64, target: u64) {
        let view = self
            .panes
            .as_mut()
            .expect("the split has a pane layout")
            .allocate_view();
        let edits = self.stack.excerpts[&source].duplicate(view, &mut self.documents);
        let id = self.stack.push(target, edits.content(&self.documents));
        self.stack.excerpts.insert(id, edits);
    }

    pub(crate) fn open_project_edits(
        &mut self,
        transaction: ProjectTransaction,
        state: &SessionSnapshot,
        focus: bool,
    ) -> Vec<Effect> {
        match (self.active_surface(), transaction.documents.as_slice()) {
            (_, []) => return Vec::new(),
            (PaneSurface::Document { buffer_id }, [edit]) if edit.buffer_id == buffer_id => {
                return Vec::new();
            }
            (PaneSurface::ProjectDiff | PaneSurface::Comparison, [edit])
                if self
                    .active_document(state)
                    .is_some_and(|pane| pane.buffer_id == edit.buffer_id) =>
            {
                return Vec::new();
            }
            (PaneSurface::Excerpts(id), [_]) => {
                let page = &self.stack.excerpts[&id];
                if let Some(project) = page.transaction_id()
                    && page.ready()
                    && page.contains(&self.documents, &transaction)
                {
                    for edits in self
                        .stack
                        .excerpts
                        .values_mut()
                        .filter(|edits| edits.transaction_id() == Some(project))
                    {
                        edits.accept_inline_edit(transaction.id);
                    }
                    return Vec::new();
                }
            }
            _ => {}
        }
        let focus = focus && self.workspace_available() && state.prompt.is_none();
        let title = transaction.title.clone();
        if let Err(error) = self.insert_project_edits(transaction, focus) {
            return vec![Effect::Error(zess_error::ErrorReport::capture(&error))];
        }
        if focus {
            Vec::new()
        } else {
            vec![Effect::Notice(format!(
                "Select {title} in :stack.open-manager and use :stack.move-to 1 to see the edits."
            ))]
        }
    }

    pub(in crate::workbench) fn search_position(&self, layer: u64) -> Option<&SearchPosition> {
        self.stack.excerpts.get(&layer)?.search_position()
    }

    pub(in crate::workbench) fn reference_pages(&self, layer: u64) -> Option<&ReferencePages> {
        self.stack.excerpts.get(&layer)?.reference_pages()
    }

    pub(in crate::workbench) fn open_references(
        &mut self,
        navigation: CursorNavigation,
        pages: ReferencePages,
        documents: Vec<DocumentRanges>,
    ) -> Result<()> {
        self.open_results(navigation, ResultSource::References(pages), documents)?;
        Ok(())
    }

    pub(in crate::workbench) fn open_search_results(
        &mut self,
        navigation: CursorNavigation,
        search: SearchPosition,
        documents: Vec<DocumentRanges>,
    ) -> Result<u64> {
        self.open_results(navigation, ResultSource::Search(search), documents)
    }

    fn open_results(
        &mut self,
        navigation: CursorNavigation,
        source: ResultSource,
        documents: Vec<DocumentRanges>,
    ) -> Result<u64> {
        let view = self
            .panes
            .as_mut()
            .context("no pane layout for results")?
            .allocate_view();
        let page = ExcerptView::results(view, source, documents, Default::default())?;
        self.insert_excerpts(page, true, navigation)
    }

    pub(in crate::workbench) fn excerpt_position(&self, layer: u64) -> Option<ExcerptPosition> {
        self.stack
            .excerpts
            .get(&layer)
            .map(|page| page.position(&self.documents))
    }

    pub(in crate::workbench) fn replace_search_results(
        &mut self,
        layer: u64,
        search: SearchPosition,
        documents: Vec<DocumentRanges>,
        position: ExcerptPosition,
    ) -> Result<()> {
        self.replace_results(layer, ResultSource::Search(search), documents, position)
    }

    pub(in crate::workbench) fn replace_references(
        &mut self,
        layer: u64,
        pages: ReferencePages,
        documents: Vec<DocumentRanges>,
    ) -> Result<()> {
        self.replace_results(
            layer,
            ResultSource::References(pages),
            documents,
            Default::default(),
        )
    }

    fn replace_results(
        &mut self,
        layer: u64,
        source: ResultSource,
        documents: Vec<DocumentRanges>,
        position: ExcerptPosition,
    ) -> Result<()> {
        let view = self
            .panes
            .as_mut()
            .context("no pane layout for results")?
            .allocate_view();
        let mut page = ExcerptView::results(view, source, documents, position)?;
        if let Err(error) = page.sync(&mut self.documents) {
            self.documents.remove_view(view);
            return Err(error);
        }
        let previous = self.swap_results(layer, page);
        if let Some(PromptTarget::SearchFilter(edit)) = &mut self.prompt
            && edit.layer == layer
            && edit.original.is_none()
        {
            edit.original = Some(previous);
        } else {
            self.documents.remove_view(previous.view_id);
        }
        Ok(())
    }

    pub(in crate::workbench) fn swap_results(
        &mut self,
        layer: u64,
        page: ExcerptView,
    ) -> ExcerptView {
        let target = self
            .stack
            .layers
            .values_mut()
            .flatten()
            .find(|entry| entry.id == layer)
            .expect("a mounted results view belongs to a stack layer");
        target.content = page.content(&self.documents);
        for &buffer in target.content.document_ids() {
            self.documents.open(buffer);
        }
        self.stack
            .excerpts
            .insert(layer, page)
            .expect("a live results layer has a view")
    }

    fn insert_project_edits(&mut self, transaction: ProjectTransaction, focus: bool) -> Result<()> {
        let navigation = self.begin_navigation(focus);
        let view = self
            .panes
            .as_mut()
            .context("no pane layout for project edits")?
            .allocate_view();
        let page = ExcerptView::new(view, transaction, ProjectEditsPosition::default())?;
        self.insert_excerpts(page, focus, navigation)?;
        Ok(())
    }

    fn insert_excerpts(
        &mut self,
        mut edits: ExcerptView,
        focus: bool,
        navigation: CursorNavigation,
    ) -> Result<u64> {
        let pane = self.active_pane().context("no active pane for excerpts")?;
        self.capture_stacks();
        let content = edits.content(&self.documents);
        for &buffer in content.document_ids() {
            self.documents.open(buffer);
        }
        edits.sync(&mut self.documents)?;
        let id = if focus {
            self.push_layer(pane.view_id, content)
        } else {
            let layer = self.stack.layer(content);
            let id = layer.id;
            let layers = self
                .stack
                .layers
                .get_mut(&pane.view_id)
                .expect("the active stack was captured");
            layers.insert(layers.len().saturating_sub(1), layer);
            id
        };
        self.stack.excerpts.insert(id, edits);
        if focus {
            self.editor.reset_input();
            self.sync_git_stack();
        }
        self.finish_navigation(navigation);
        Ok(id)
    }

    pub(crate) fn project_history_changed(
        &mut self,
        transaction: &ProjectTransaction,
    ) -> Vec<Effect> {
        let mut effects = Vec::new();
        for edits in self
            .stack
            .excerpts
            .values_mut()
            .filter(|edits| edits.transaction_id() == Some(transaction.id))
        {
            if let Err(error) = edits
                .update(transaction.clone())
                .and_then(|()| edits.sync(&mut self.documents))
            {
                effects.push(Effect::Error(zess_error::ErrorReport::capture(&error)));
            }
        }
        effects
    }

    pub(in crate::workbench) fn excerpt_command(
        &mut self,
        name: &str,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<bool> {
        let PaneSurface::Excerpts(id) = self.active_surface() else {
            return Ok(false);
        };
        let navigation = ProjectEditsCommand::parse(name)
            .filter(|(_, scope)| *scope == self.stack.excerpts[&id].scope());
        let text = TextCommand::parse(name);
        if navigation.is_none() && text.is_none() {
            return Ok(false);
        }
        let document = self.excerpt_document(id);
        if document.is_some_and(|pane| self.documents.is_reloading(pane.buffer_id)) {
            return Ok(true);
        }
        let document = document.context("The excerpt is not available at this document version.");
        let count = self.command_count(state).value();
        if let Some((command, _)) = navigation {
            if let ProjectEditsCommand::ChangePage { forward } = command {
                if self.search_position(id).is_some() {
                    self.change_search_page(id, forward, state)?;
                    return Ok(true);
                }
                return self.reference_page(forward);
            }
            let document = document?;
            self.jump(|workbench| {
                if let ProjectEditsCommand::OpenSource = command {
                    workbench.cancel_active_command(state);
                    let view = workbench
                        .active_pane()
                        .context("no pane for the full file")?
                        .view_id;
                    let jump = workbench
                        .documents
                        .text_for_view(document)
                        .context("document is loading")?
                        .track_jump(document.view_id);
                    workbench.visit_jump_document(view, document.buffer_id)?;
                    workbench.documents.edit(document.buffer_id, view, |text| {
                        text.restore_jump(view, &jump);
                        Ok(TextEffect::default())
                    })?;
                } else {
                    workbench.stack.excerpts.get_mut(&id).unwrap().move_change(
                        &mut workbench.documents,
                        command == ProjectEditsCommand::Next,
                        count.unwrap_or(1),
                    )?;
                }
                Ok(())
            })?;
            return Ok(true);
        }
        let document = document?;
        match text {
            Some(command @ (TextCommand::Undo | TextCommand::Redo)) => {
                self.cancel_active_command(state);
                self.excerpt_history(id, document, command, count.unwrap_or(1), effects)?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn excerpt_history(
        &mut self,
        layer: u64,
        document: DocumentPane,
        command: TextCommand,
        count: usize,
        effects: &mut Vec<Effect>,
    ) -> Result<()> {
        let direction = if command == TextCommand::Undo {
            ProjectHistoryDirection::Undo
        } else {
            ProjectHistoryDirection::Redo
        };
        let DocumentPane { buffer_id, view_id } = document;
        let (steps, project) = self
            .documents
            .text_for_view(document)
            .context("document is loading")?
            .excerpt_history_plan(view_id, direction, count)?;
        if let Some(transaction) = project {
            ensure!(
                self.stack.excerpts[&layer].owns_transaction(transaction),
                "Undo or redo this project edit from its own results page."
            );
        }
        if steps > 0 {
            let effect = self.documents.edit(buffer_id, view_id, |text| {
                let mut effect = TextEffect::default();
                for _ in 0..steps {
                    effect = text.execute(view_id, command)?;
                }
                Ok(effect)
            })?;
            self.text_effect(document, effect, effects);
        }
        if let Some(transaction) = project {
            effects.push(Effect::Command(CommandAction::ProjectHistory {
                transaction,
                direction,
            }));
        }
        Ok(())
    }
}
