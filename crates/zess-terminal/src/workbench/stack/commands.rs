use super::*;

impl Workbench {
    fn open_manager(&mut self, view: u64) -> Result<()> {
        let placement = self
            .editor
            .catalog()
            .and_then(|c| c.status.view_options.get("stack-manager"))
            .and_then(|options| options["placement"].as_str())
            .and_then(direction);
        let host = placement.map_or(view, |side| self.split_stack(view, side));
        self.stack
            .push(host, LayerContent::Manager(Manager::new(view).position));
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

    fn move_to_row(&mut self, view: u64, ids: &[u64], arg: &str) -> Result<()> {
        let row = arg.parse::<usize>().context("expected a destination row")?;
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
                    pages.set_stack_positions(vec![], false);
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

    fn selected_layers(&mut self, host: u64, rows: &[Row], name: &str, arg: &str) -> Vec<u64> {
        let count = std::mem::take(&mut self.page_count).value().unwrap_or(1);
        if name == "data.select-register" {
            self.stack.choosing_register = true;
            return vec![];
        }
        let manager = self
            .stack_manager_mut(host)
            .expect("row selection requires an active manager");
        if name.starts_with("data.") && manager.navigate(name, count, rows) {
            return vec![];
        }
        let selected = manager.selected(rows);
        match arg {
            "before-selection" => rows
                .iter()
                .take_while(|r| !selected.contains(&r.id))
                .map(|r| r.id)
                .collect(),
            "after-selection" => rows
                .iter()
                .rev()
                .take_while(|r| !selected.contains(&r.id))
                .map(|r| r.id)
                .collect(),
            _ => selected,
        }
    }

    pub(in crate::workbench) fn stack_command(
        &mut self,
        name: &str,
        argument: &Value,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<bool> {
        let Some(pane) = self.active_pane() else {
            return Ok(false);
        };
        let host = pane.view_id;
        let manager = self.active_manager().map(|m| m.position.target);
        let closing = matches!(name, "quit" | "quit!" | "write-quit");
        let is_stack = name.starts_with("stack.");
        if manager.is_none() && !is_stack && !closing && name != "write" {
            return Ok(false);
        }
        if self.draft.is_some()
            || self.page_document.is_some()
            || self.pages.live_document().is_some()
        {
            return Ok(false);
        }
        if manager.is_some()
            && let Some(digit) = page_count_digit(name)
        {
            self.page_count.push(digit);
            return Ok(true);
        }
        self.capture_stacks();
        if name == "stack.open-manager" {
            self.open_manager(host)?;
            return Ok(true);
        }
        let arg = argument["argument"].as_str().unwrap_or("");
        if closing || name == "write" {
            return self.write_or_close_layer(host, name, arg, state, effects);
        }
        if manager.is_some() && name == "undo" {
            self.undo_stack(state, effects)?;
            return Ok(true);
        }
        let view = manager.unwrap_or(host);
        let ids = if manager.is_some() {
            let Some(rows) = self.stack_rows(view, state) else {
                return Ok(name.starts_with("data.")
                    || is_stack
                    || matches!(
                        name,
                        "delete" | "delete-without-yank" | "yank" | "paste-before" | "paste-after"
                    ));
            };
            self.selected_layers(host, &rows, name, arg)
        } else {
            vec![self.stack_top(host).unwrap()]
        };
        if ids.is_empty() {
            return Ok(true);
        }
        let register = self.stack.register.take().unwrap_or('"');
        if let Some(side) = name
            .strip_prefix("stack.split-")
            .or_else(|| name.strip_prefix("stack.move-"))
            .and_then(direction)
        {
            self.move_direction(view, &ids, side, name.starts_with("stack.split-"))?;
            return Ok(true);
        }
        ensure!(manager.is_some(), "open the Stack Manager to select layers");
        match name {
            "stack.move-to" => self.move_to_row(view, &ids, arg)?,
            "stack.save-and-remove" => self.save_layers(ids, true, state, effects)?,
            "stack.force-remove" | "delete-without-yank" => {
                self.remove_layers(&ids, name == "stack.force-remove", state, effects)?;
            }
            "delete" | "yank" => {
                let entries = self.stack.layers[&view]
                    .iter()
                    .filter(|l| ids.contains(&l.id))
                    .map(|l| l.content.clone())
                    .collect();
                if name == "delete" {
                    self.remove_layers(&ids, false, state, effects)?;
                }
                self.stack.registers.insert(register, entries);
            }
            "paste-before" | "paste-after" => {
                self.paste_layers(view, &ids, register, name == "paste-before")?;
            }
            _ => return Ok(name.starts_with("data.")),
        }
        Ok(true)
    }
}
