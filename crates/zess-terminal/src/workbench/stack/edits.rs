use super::*;
use project_edits::ProjectEdits;
use zess_plugin::ProjectEditsCommand;
use zess_protocol::{
    ProjectHistoryDirection, ProjectTransaction, workspace_view::ProjectEditsPosition,
};

impl Workbench {
    pub(in crate::workbench) fn project_edits_document(&self, id: u64) -> Option<DocumentPane> {
        let edits = self.stack.edits.get(&id)?;
        edits.ready().then(|| edits.active_document())
    }

    pub(in crate::workbench) fn sync_project_edits(&mut self) -> Result<()> {
        for edits in self.stack.edits.values_mut() {
            edits.sync(&mut self.documents)?;
        }
        Ok(())
    }

    pub(super) fn restore_project_edits(&mut self) -> Result<()> {
        let Some(panes) = &mut self.panes else {
            return Ok(());
        };
        for layer in self.stack.layers.values().flatten() {
            let LayerContent::ProjectEdits {
                transaction,
                position,
            } = &layer.content
            else {
                continue;
            };
            if let std::collections::btree_map::Entry::Vacant(entry) =
                self.stack.edits.entry(layer.id)
            {
                let edits = ProjectEdits::new(
                    panes.allocate_view(),
                    transaction.clone(),
                    position.clone(),
                )?;
                for edit in &transaction.documents {
                    self.documents.open(edit.buffer_id);
                }
                entry.insert(edits);
            }
        }
        self.sync_project_edits()
    }

    pub(in crate::workbench) fn split_project_edits(&mut self, source: u64, target: u64) {
        let view = self
            .panes
            .as_mut()
            .expect("the split has a pane layout")
            .allocate_view();
        let edits = self.stack.edits[&source].duplicate(view, &mut self.documents);
        let id = self.stack.push(target, edits.content(&self.documents));
        self.stack.edits.insert(id, edits);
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
            (PaneSurface::ProjectEdits(id), [_]) => {
                let page = &self.stack.edits[&id];
                if page.ready() && page.contains(&self.documents, &transaction) {
                    let project = page.id();
                    for edits in self
                        .stack
                        .edits
                        .values_mut()
                        .filter(|edits| edits.id() == project)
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

    fn insert_project_edits(&mut self, transaction: ProjectTransaction, focus: bool) -> Result<()> {
        let pane = self
            .active_pane()
            .context("no active pane for project edits")?;
        self.capture_stacks();
        let origin = focus.then(|| self.jump_location()).flatten();
        let view = self
            .panes
            .as_mut()
            .context("no pane layout for project edits")?
            .allocate_view();
        let mut edits = ProjectEdits::new(view, transaction, ProjectEditsPosition::default())?;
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
        self.stack.edits.insert(id, edits);
        if focus {
            self.editor.reset_input();
            self.sync_git_stack();
            self.record_jump(origin);
        }
        Ok(())
    }

    pub(crate) fn project_history_changed(
        &mut self,
        transaction: &ProjectTransaction,
    ) -> Vec<Effect> {
        let mut effects = Vec::new();
        for edits in self
            .stack
            .edits
            .values_mut()
            .filter(|edits| edits.id() == transaction.id)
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

    pub(in crate::workbench) fn project_edits_command(
        &mut self,
        name: &str,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<bool> {
        let PaneSurface::ProjectEdits(id) = self.active_surface() else {
            return Ok(false);
        };
        let navigation = ProjectEditsCommand::parse(name);
        let text = TextCommand::parse(name);
        if navigation.is_none() && text.is_none() {
            return Ok(false);
        }
        let document = self
            .project_edits_document(id)
            .context("The project edit is not available at this document version.")?;
        if self.documents.is_reloading(document.buffer_id) {
            return Ok(true);
        }
        let count = self.command_count(state).value();
        if let Some(command) = navigation {
            let origin = self.jump_location();
            match command {
                ProjectEditsCommand::Previous | ProjectEditsCommand::Next => {
                    self.stack.edits.get_mut(&id).unwrap().move_change(
                        &mut self.documents,
                        command == ProjectEditsCommand::Next,
                        count.unwrap_or(1),
                    )?;
                }
                ProjectEditsCommand::OpenSource => {
                    self.cancel_active_command(state);
                    let view = self
                        .active_pane()
                        .context("no pane for the full file")?
                        .view_id;
                    let jump = self
                        .documents
                        .text_for_view(document)
                        .context("document is loading")?
                        .track_jump(document.view_id);
                    self.visit_jump_document(view, document.buffer_id)?;
                    self.documents.edit(document.buffer_id, view, |text| {
                        text.restore_jump(view, &jump);
                        Ok(TextEffect::default())
                    })?;
                }
            }
            self.record_jump(origin);
            return Ok(true);
        }
        match text {
            Some(command @ (TextCommand::GotoFileStart | TextCommand::GotoFileEnd)) => {
                let origin = self.jump_location();
                self.stack.edits.get_mut(&id).unwrap().move_boundary(
                    &mut self.documents,
                    command == TextCommand::GotoFileEnd,
                    count,
                )?;
                self.record_jump(origin);
            }
            Some(command @ (TextCommand::MoveUp | TextCommand::MoveDown)) => {
                self.stack.edits.get_mut(&id).unwrap().move_vertical(
                    &mut self.documents,
                    command == TextCommand::MoveDown,
                    count.unwrap_or(1),
                )?;
            }
            Some(command @ (TextCommand::Undo | TextCommand::Redo)) => {
                self.cancel_active_command(state);
                self.project_edits_history(id, document, command, count.unwrap_or(1), effects)?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn project_edits_history(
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
                self.stack.edits[&layer].owns_transaction(transaction),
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
