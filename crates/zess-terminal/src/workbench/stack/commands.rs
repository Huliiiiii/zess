use super::*;
use zess_plugin::{DataCommand, StackCommand};

impl Workbench {
    fn open_manager(&mut self, view: u64) -> Result<()> {
        let host = match self.editor.manager_placement() {
            zess_plugin::Placement::Current => view,
            zess_plugin::Placement::Split(side) => self.split_stack(view, side, SplitRatio::EQUAL),
        };
        let mut manager = Manager::new(view);
        let mut layer = self
            .stack
            .layer(LayerContent::Manager(manager.position.clone()));
        let primary = if host == view {
            layer.id
        } else {
            self.stack_top(view)
                .expect("the stack being managed has a visible layer")
        };
        manager.select(&[primary]);
        layer.content = LayerContent::Manager(manager.position);
        self.stack.layers.get_mut(&host).unwrap().push(layer);
        self.project_stacks()
    }

    fn move_direction(
        &mut self,
        source: u64,
        ids: &[u64],
        side: Direction,
        split: bool,
        state: &SessionSnapshot,
    ) -> Result<()> {
        self.move_to_pane(source, ids, state, |workbench| {
            if split {
                Ok(workbench.split_stack(source, side, SplitRatio::EQUAL))
            } else {
                let area = workbench.editor_area(
                    workbench.width,
                    workbench.editor.source_height(workbench.height),
                );
                workbench
                    .panes
                    .as_ref()
                    .unwrap()
                    .neighbor(source, side, area)
                    .context("no adjacent pane in that direction")
            }
        })
    }

    fn move_to_row(&mut self, view: u64, ids: &[u64], row: usize) -> Result<()> {
        let end = self.stack.layers[&view].len() - ids.len() + 1;
        ensure!(
            (1..=end).contains(&row),
            "destination row must be between 1 and {end}"
        );
        self.move_layers(
            view,
            ids,
            view,
            end - row,
            self.active_pane().unwrap().view_id,
        )
    }

    pub(in crate::workbench) fn remove_layers(
        &mut self,
        ids: &[u64],
        force: bool,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<bool> {
        if ids.is_empty() || !ids.iter().all(|&id| self.stack_layer_view(id).is_some()) {
            return Ok(false);
        }
        let active = self.active_pane().context("no active pane")?;
        let last_group = self
            .stack
            .layers
            .values()
            .flatten()
            .all(|layer| ids.contains(&layer.id));
        if last_group {
            self.stack.protect_editors(|_, id| ids.contains(&id))?;
        }
        if last_group && force {
            let (buffers, models) = self.save_targets(self.stack.layers.values().flatten(), state);
            effects.push(Effect::Command(CommandAction::ForceClientExit {
                buffers: buffers
                    .into_iter()
                    .filter_map(|(id, modified)| modified.then_some(id))
                    .collect(),
                models: models
                    .into_iter()
                    .filter_map(|(id, modified)| modified.then_some(id))
                    .collect(),
            }));
            return Ok(true);
        }
        if last_group {
            return Ok(self.request_stack_exit(active, false, state, effects));
        }
        let layers = &self.stack.layers[&active.view_id];
        let removal = if force {
            Removal::Force(effects)
        } else if layers.len() > 1
            && matches!(
                (ids, layers.last()),
                ([id], Some(Layer { id: top, content: LayerContent::Page(page), .. }))
                    if id == top && !self.pages.modified(page.model_id())
            )
        {
            Removal::CachePage
        } else {
            Removal::Close
        };
        self.detach_layers(ids, state, removal)?;
        Ok(true)
    }

    fn paste_layers(&mut self, view: u64, ids: &[u64], register: char, before: bool) -> Result<()> {
        let Some(entries) = self.stack.registers.get(&register).cloned() else {
            return Ok(());
        };
        self.check_restore(entries.iter())?;
        let layers = &self.stack.layers[&view];
        let at = if before {
            layers
                .iter()
                .rposition(|l| ids.contains(&l.id))
                .map(|i| i + 1)
        } else {
            layers.iter().position(|l| ids.contains(&l.id))
        }
        .unwrap_or(layers.len());
        let copied = entries
            .into_iter()
            .map(|mut content| {
                match &mut content {
                    LayerContent::Page(page) => **page = self.pages.clone_stack_position(page),
                    LayerContent::GitSidebar { target, .. } => *target = None,
                    _ => {}
                }
                self.stack.layer(content)
            })
            .collect::<Vec<_>>();
        let inserted = copied.iter().map(|layer| layer.id).collect();
        self.stack
            .layers
            .get_mut(&view)
            .unwrap()
            .splice(at..at, copied);
        self.record_insert(inserted, self.active_pane().unwrap().view_id);
        self.project_stacks()
    }

    pub(in crate::workbench) fn stack_register_key(&mut self, key: &str) -> bool {
        if !std::mem::take(&mut self.stack.choosing_register) {
            return false;
        }
        self.stack.register = key.chars().next().filter(|_| key.chars().count() == 1);
        true
    }

    pub(in crate::workbench) fn write_or_close_layer(
        &mut self,
        host: u64,
        command: WriteOrQuit<'_>,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<bool> {
        let top = self.stack.layers[&host].last().unwrap();
        let id = top.id;
        match (command, &top.content) {
            (WriteOrQuit::Quit { force }, _) => {
                self.remove_layers(&[id], force, state, effects)?;
            }
            (WriteOrQuit::Write { path, close: true }, LayerContent::Document { .. }) => {
                self.save_layer_as(id, path.map(str::to_owned))?;
            }
            (
                WriteOrQuit::Write { close: false, .. },
                LayerContent::Document { .. } | LayerContent::Page(_),
            ) => {
                return Ok(false);
            }
            (
                WriteOrQuit::Write { path: Some(_), .. },
                LayerContent::ProjectEdits { .. } | LayerContent::Results { .. },
            ) => {
                anyhow::bail!("Open the full file to save it under a different path.")
            }
            (WriteOrQuit::Write { close, .. }, _) => {
                self.save_layers(vec![id], close, state, effects)?;
            }
        }
        Ok(true)
    }

    fn navigate_manager(&mut self, host: u64, name: &str) -> Result<bool> {
        if let Some(digit) = page_count_digit(name) {
            self.page_count.push(digit);
            return Ok(true);
        }
        let Some(command) = DataCommand::parse(name) else {
            return Ok(false);
        };
        if command == DataCommand::Refresh {
            anyhow::bail!("the Stack Manager does not support refresh");
        }
        if command == DataCommand::SelectRegister {
            self.stack.choosing_register = true;
            return Ok(true);
        }
        let Some((manager, layers)) = self.stack.manager_rows(host) else {
            return Ok(false);
        };
        let count = self.page_count.value().unwrap_or(1);
        let handled = manager.navigate(command, count, layers);
        if handled {
            self.page_count.clear();
        }
        Ok(handled)
    }

    pub(in crate::workbench) fn stack_command(
        &mut self,
        name: &str,
        argument: Option<&str>,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<bool> {
        let Some(pane) = self.active_pane() else {
            return Ok(false);
        };
        let host = pane.view_id;
        let manager = self.active_manager().map(|m| m.position.target);
        if manager.is_none() && !name.starts_with("stack.") {
            return Ok(false);
        }
        self.require_workspace()?;
        let Some(command) = StackCommand::parse(name, argument)? else {
            if manager.is_some() {
                return self.navigate_manager(host, name);
            }
            return Ok(false);
        };
        if matches!(command, StackCommand::Undo | StackCommand::Redo) {
            ensure!(
                !self.modal_input_active(),
                "return to a pane before changing the layout"
            );
            self.cancel_active_command(state);
            self.capture_stacks();
            self.replay_stack(command, state, effects)?;
            return Ok(true);
        }
        self.page_count.clear();
        if command == StackCommand::OpenManager {
            self.capture_stacks();
            self.open_manager(host)?;
            return Ok(true);
        }
        let view = manager.unwrap_or(host);
        let ids = if manager.is_some() {
            let Some((manager, layers)) = self.stack.manager_rows(host) else {
                return Ok(true);
            };
            if let StackCommand::Select(range) = command {
                manager.select_range(layers, range);
                return Ok(true);
            }
            let ids = manager.selected(layers, command.range());
            if ids.is_empty()
                && !matches!(
                    command,
                    StackCommand::PasteBefore | StackCommand::PasteAfter
                )
            {
                return Ok(true);
            }
            self.capture_stacks();
            ids
        } else {
            ensure!(
                matches!(command, StackCommand::Move(_) | StackCommand::Split(_)),
                "open the Stack Manager to select layers"
            );
            self.capture_stacks();
            vec![
                self.stack_top(host)
                    .expect("a captured pane has a visible layer"),
            ]
        };
        self.apply_to_layers(view, ids, command, state, effects)?;
        Ok(true)
    }

    fn apply_to_layers(
        &mut self,
        view: u64,
        ids: Vec<u64>,
        command: StackCommand,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<()> {
        if matches!(
            command,
            StackCommand::Yank(_) | StackCommand::Delete(_) | StackCommand::SaveAndRemove
        ) {
            self.stack.protect_editors(|_, id| ids.contains(&id))?;
        }
        let register = self.stack.register.take().unwrap_or('"');
        match command {
            StackCommand::Move(side) | StackCommand::Split(side) => {
                self.move_direction(
                    view,
                    &ids,
                    side,
                    matches!(command, StackCommand::Split(_)),
                    state,
                )?;
            }
            StackCommand::MoveTo(row) => self.move_to_row(view, &ids, row)?,
            StackCommand::SaveAndRemove => self.save_layers(ids, true, state, effects)?,
            StackCommand::ForceRemove | StackCommand::DeleteWithoutYank(_) => {
                self.remove_layers(&ids, command == StackCommand::ForceRemove, state, effects)?;
            }
            StackCommand::Delete(_) | StackCommand::Yank(_) => {
                let entries = self.stack.layers[&view]
                    .iter()
                    .filter(|l| ids.contains(&l.id))
                    .map(|l| l.content.clone())
                    .collect();
                if matches!(command, StackCommand::Yank(_))
                    || self.remove_layers(&ids, false, state, effects)?
                {
                    self.stack.registers.insert(register, entries);
                }
            }
            StackCommand::PasteBefore | StackCommand::PasteAfter => {
                self.paste_layers(view, &ids, register, command == StackCommand::PasteBefore)?;
            }
            StackCommand::Select(_)
            | StackCommand::OpenManager
            | StackCommand::Undo
            | StackCommand::Redo => {
                unreachable!()
            }
        }
        Ok(())
    }
}
