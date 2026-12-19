use super::*;
use zess_plugin::StackCommand;

impl Workbench {
    fn open_manager(&mut self, view: u64) -> Result<()> {
        let host = match self.editor.manager_placement() {
            zess_plugin::Placement::Current => view,
            zess_plugin::Placement::Split(side) => self.split_stack(view, side),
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
    ) -> Result<()> {
        let target = if split {
            self.remember_edit();
            self.split_stack(source, side)
        } else {
            let area = self.editor_area(self.width, self.editor.source_height(self.height));
            let target = self
                .panes
                .as_ref()
                .unwrap()
                .neighbor(source, side, area)
                .context("no adjacent pane in that direction")?;
            self.remember_edit();
            target
        };
        let moved = self.stack.remove(ids);
        self.stack.layers.get_mut(&target).unwrap().extend(moved);
        if self.stack.layers[&source].is_empty() {
            self.focus_pane(target);
        }
        self.project_stacks()
    }

    fn move_to_row(&mut self, view: u64, ids: &[u64], row: usize) -> Result<()> {
        let end = self.stack.layers[&view].len() - ids.len() + 1;
        ensure!(
            (1..=end).contains(&row),
            "destination row must be between 1 and {end}"
        );
        self.remember_edit();
        let moved = self.stack.remove(ids);
        let index = end - row;
        self.stack
            .layers
            .get_mut(&view)
            .unwrap()
            .splice(index..index, moved);
        self.project_stacks()
    }

    pub(in crate::workbench) fn remove_layers(
        &mut self,
        ids: &[u64],
        force: bool,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<()> {
        let last_group = self
            .stack
            .layers
            .values()
            .flatten()
            .all(|layer| ids.contains(&layer.id));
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
            return Ok(());
        }
        self.check_removal(ids, force, state, effects)?;
        if self
            .stack
            .layers
            .values()
            .flatten()
            .all(|l| ids.contains(&l.id))
        {
            let pane = self.active_pane().context("no active pane")?;
            self.request_stack_exit(pane, force, state, effects);
            return Ok(());
        }
        self.remember_edit();
        let removed = self.stack.remove(ids);
        self.project_stacks()?;
        self.release_removed_pages(removed);
        Ok(())
    }

    fn release_removed_pages(&mut self, removed: Vec<Layer>) {
        for layer in removed {
            if let LayerContent::Page(page) = layer.content {
                let model = page.model_id();
                let last = !self.stack.layers.values().flatten().any(|layer| {
                    let LayerContent::Page(other) = &layer.content else {
                        return false;
                    };
                    other.model_id() == model
                });
                let subscribed_copy = self.stack.layers.iter().any(|(&view, layers)| {
                    let Some(LayerContent::Page(visible)) =
                        layers.last().map(|layer| &layer.content)
                    else {
                        return false;
                    };
                    visible.model_id() == model
                        && self
                            .pane_pages(view)
                            .is_some_and(|pages| pages.subscription().is_some())
                });
                self.pages.discard_stack_page(&page, last, subscribed_copy);
            }
        }
    }

    fn undo_stack(&mut self, state: &SessionSnapshot, effects: &mut Vec<Effect>) -> Result<()> {
        let edit = self.stack.undo.last().context("no stack edit to undo")?;
        let retained = edit
            .layers
            .values()
            .flatten()
            .map(|l| l.id)
            .collect::<BTreeSet<_>>();
        let removed = self
            .stack
            .layers
            .values()
            .flatten()
            .filter(|l| !retained.contains(&l.id))
            .map(|l| l.id)
            .collect::<Vec<_>>();
        self.check_removal(&removed, false, state, effects)?;
        let removed = self.stack.remove(&removed);
        let mut edit = self.stack.undo.pop().unwrap();
        let layout = self.panes.as_ref().unwrap();
        let previous = layout.active().view_id;
        edit.layout.preserve_next_view(layout);
        for pane in layout.panes() {
            if !edit.layers.contains_key(&pane.view_id) {
                if let Some(pages) = self.pages_mut(pane.view_id) {
                    pages.take_resources(&mut crate::pages::PageResources::default());
                }
                self.remove_pane_view(pane.view_id);
            }
        }
        self.panes = Some(edit.layout);
        self.set_page_focus(previous);
        self.other_pages
            .retain(|view, _| edit.layers.contains_key(view));
        for &view in edit.layers.keys() {
            if self.active_pane().unwrap().view_id != view && !self.other_pages.contains_key(&view)
            {
                let mut pages = self.pages.sibling();
                pages.set_focused(false);
                self.other_pages.insert(view, pages);
            }
        }
        self.stack.layers = edit.layers;
        self.project_stacks()?;
        self.release_removed_pages(removed);
        Ok(())
    }

    fn paste_layers(&mut self, view: u64, ids: &[u64], register: char, before: bool) -> Result<()> {
        let Some(entries) = self.stack.registers.get(&register).cloned() else {
            return Ok(());
        };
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
        self.remember_edit();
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
        self.stack
            .layers
            .get_mut(&view)
            .unwrap()
            .splice(at..at, copied);
        self.project_stacks()
    }

    pub(in crate::workbench) fn stack_register_key(&mut self, key: &str) -> bool {
        if !std::mem::take(&mut self.stack.choosing_register) {
            return false;
        }
        self.stack.register = key.chars().next().filter(|_| key.chars().count() == 1);
        true
    }

    fn write_or_close_layer(
        &mut self,
        host: u64,
        name: &str,
        arg: &str,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<bool> {
        let layers = &self.stack.layers[&host];
        let top = layers.last().unwrap();
        let id = top.id;
        match &top.content {
            LayerContent::Document { .. } if name == "write-quit" => {
                let path = (!arg.is_empty()).then(|| arg.to_owned());
                self.save_layer_as(id, path)?;
            }
            LayerContent::Document { .. }
                if name == "write" || (layers.len() == 1 && self.stack.layers.len() == 1) =>
            {
                return Ok(false);
            }
            LayerContent::Page(_) if name == "write" => return Ok(false),
            LayerContent::Page(page)
                if name == "quit" && layers.len() > 1 && !self.pages.stack_page_info(page).2 =>
            {
                self.remember_edit();
                self.stack.remove(&[id]);
                self.pages.cache_stack_top();
                self.project_stacks()?;
            }
            LayerContent::GitSidebar { .. } if self.stack.layers.len() > 1 => return Ok(false),
            _ if matches!(name, "write" | "write-quit") => {
                self.save_layers(vec![id], name == "write-quit", state, effects)?;
            }
            _ => self.remove_layers(&[id], name == "quit!", state, effects)?,
        }
        Ok(true)
    }

    fn navigate_manager(&mut self, host: u64, name: &str) -> Result<bool> {
        if let Some(digit) = page_count_digit(name) {
            self.page_count.push(digit);
            return Ok(true);
        }
        if name == "data.refresh" {
            anyhow::bail!("the Stack Manager does not support refresh");
        }
        if name == "data.select-register" {
            self.stack.choosing_register = true;
            return Ok(true);
        }
        let Some((manager, layers)) = self.stack.manager_rows(host) else {
            return Ok(false);
        };
        let count = self.page_count.value().unwrap_or(1);
        let handled = manager.navigate(name, count, layers);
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
        let closing = matches!(name, "quit" | "quit!" | "write-quit" | "write");
        if manager.is_none() && !name.starts_with("stack.") && !closing {
            return Ok(false);
        }
        if self.draft.is_some()
            || self.page_document.is_some()
            || self.pages.live_document().is_some()
        {
            return Ok(false);
        }
        if closing {
            self.capture_stacks();
            return self.write_or_close_layer(
                host,
                name,
                argument.unwrap_or_default(),
                state,
                effects,
            );
        }
        let Some(command) = StackCommand::parse(name, argument)? else {
            if manager.is_some() {
                return self.navigate_manager(host, name);
            }
            return Ok(false);
        };
        self.page_count.clear();
        if command == StackCommand::OpenManager {
            self.capture_stacks();
            self.open_manager(host)?;
            return Ok(true);
        }
        if command == StackCommand::Undo {
            self.capture_stacks();
            self.undo_stack(state, effects)?;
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
        let register = self.stack.register.take().unwrap_or('"');
        match command {
            StackCommand::Move(side) | StackCommand::Split(side) => {
                self.move_direction(view, &ids, side, matches!(command, StackCommand::Split(_)))?;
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
                if matches!(command, StackCommand::Delete(_)) {
                    self.remove_layers(&ids, false, state, effects)?;
                }
                self.stack.registers.insert(register, entries);
            }
            StackCommand::PasteBefore | StackCommand::PasteAfter => {
                self.paste_layers(view, &ids, register, command == StackCommand::PasteBefore)?;
            }
            StackCommand::Select(_) | StackCommand::OpenManager | StackCommand::Undo => {
                unreachable!()
            }
        }
        Ok(())
    }
}
