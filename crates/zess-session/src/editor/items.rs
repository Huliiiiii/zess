use zess_plugin::PageDataSource;
use zess_plugin::command_menu::filter_help_rows;

use super::*;
use super::{ScrollMode, ui::HelpContext};

impl View {
    pub(super) fn horizontal_scroll_limit(&self) -> usize {
        self.location
            .columns
            .horizontal_scroll_limit(self.viewport_width)
    }

    pub(super) fn item_ids(&self) -> Vec<String> {
        let mut ids = Vec::new();
        let mut seen = HashSet::new();
        for row in &self.location.display.rows {
            if !row.id.is_empty() && seen.insert(&row.id) {
                ids.push(row.id.clone());
            }
        }
        ids
    }

    pub(super) fn project_items(&mut self, display: &Display, help: Option<&HelpContext>) {
        self.jump = None;
        self.location.set_display(display.clone());
        if let ItemFilter::Text(filter) = &self.location.filter
            && !filter.is_empty()
        {
            if help.is_some() {
                self.location.display.rows = filter_help_rows(&display.rows, filter);
            } else {
                let visible = display
                    .rows
                    .iter()
                    .filter(|row| filter.is_match(&row.text))
                    .map(|row| row.id.as_str())
                    .collect::<HashSet<_>>();
                self.location
                    .display
                    .rows
                    .retain(|row| visible.contains(row.id.as_str()));
            }
            for row in &mut self.location.display.rows {
                if !row.id.is_empty() {
                    row.matches = filter.match_ranges(&row.text);
                }
            }
        }
        self.location.columns = zess_ui::RowColumns::measure(
            &self.location.display.rows,
            self.location.display.column_alignment,
        );
        self.reconcile_selection();
    }

    pub(super) fn reconcile_selection(&mut self) {
        self.location
            .selection
            .reconcile(&self.location.display.rows);
    }

    pub(super) fn accept_register_key(&mut self, key: &str) -> bool {
        if !matches!(self.register, RegisterInput::Selecting) {
            return false;
        }
        let key = if matches!(key, "space" | "Space") {
            " "
        } else {
            key
        };
        let mut characters = key.chars();
        self.register = if let (Some(character), None) = (characters.next(), characters.next()) {
            RegisterInput::Selected(character)
        } else {
            self.count.clear();
            RegisterInput::None
        };
        true
    }

    fn apply_item_selection(
        &mut self,
        command: DataCommand,
        source: PageDataSource,
    ) -> Option<SelectionChange> {
        self.jump = None;
        self.location.scroll_mode = ScrollMode::FollowSelection;
        let count = std::mem::take(&mut self.count).value();
        self.reconcile_selection();
        let ids = self.item_ids();
        if ids.is_empty()
            && !matches!(
                command,
                DataCommand::SelectMode
                    | DataCommand::Escape
                    | DataCommand::KeepPrimary
                    | DataCommand::SelectAll
            )
        {
            return None;
        }
        let current = self
            .location
            .selection
            .primary
            .as_ref()
            .and_then(|id| ids.iter().position(|other| id == other))
            .unwrap_or(0);
        let last = ids.len().saturating_sub(1);
        match command {
            DataCommand::SelectMode => {
                if self.location.mode == ModeId::SELECT {
                    self.location.mode = ModeId::NORMAL;
                } else {
                    self.location.mode = ModeId::SELECT;
                    self.location.selection.anchor = self.location.selection.primary.clone();
                }
            }
            DataCommand::Escape | DataCommand::KeepPrimary => {
                self.location.mode = ModeId::NORMAL;
                self.select_primary();
            }
            DataCommand::CopySelectionDown => {
                let next = ids[(current + 1).min(last)].clone();
                if !self.location.selection.selected.contains(&next) {
                    self.location.selection.selected.push(next.clone());
                }
                self.location.selection.primary = Some(next.clone());
                self.location.selection.anchor = Some(next);
            }
            DataCommand::SelectAll => self.location.selection.selected = ids,
            DataCommand::MoveDown
            | DataCommand::MoveUp
            | DataCommand::Tree(_)
            | DataCommand::GotoFirst
            | DataCommand::GotoLast
            | DataCommand::PageHalfDown
            | DataCommand::PageHalfUp
            | DataCommand::ExtendLines => {
                self.move_item_selection(command, &ids, current, count, source)?;
            }
            DataCommand::SelectRegister
            | DataCommand::GotoWord
            | DataCommand::Filter
            | DataCommand::Refresh => {
                unreachable!("handled before selection movement")
            }
        }
        let navigation = match command {
            DataCommand::MoveDown | DataCommand::MoveUp | DataCommand::ExtendLines => {
                Some(if count.is_some() {
                    ItemNavigation::Jump
                } else {
                    ItemNavigation::Step
                })
            }
            DataCommand::CopySelectionDown => Some(ItemNavigation::Step),
            DataCommand::GotoFirst
            | DataCommand::GotoLast
            | DataCommand::Tree(_)
            | DataCommand::PageHalfDown
            | DataCommand::PageHalfUp => Some(ItemNavigation::Jump),
            _ => None,
        };
        Some(SelectionChange { navigation })
    }

    fn move_item_selection(
        &mut self,
        command: DataCommand,
        ids: &[String],
        current: usize,
        count: Option<usize>,
        source: PageDataSource,
    ) -> Option<()> {
        let repeat = count.unwrap_or(1).max(1);
        let last = ids.len().saturating_sub(1);
        let page_scroll = match command {
            DataCommand::PageHalfDown => Some(zess_ui::HalfPageScroll::new(
                self.viewport_height,
                repeat,
                zess_ui::ScrollDirection::Down,
            )),
            DataCommand::PageHalfUp => Some(zess_ui::HalfPageScroll::new(
                self.viewport_height,
                repeat,
                zess_ui::ScrollDirection::Up,
            )),
            _ => None,
        };
        let target = match command {
            DataCommand::MoveDown | DataCommand::ExtendLines => {
                current.saturating_add(repeat).min(last)
            }
            DataCommand::MoveUp => current.saturating_sub(repeat),
            DataCommand::Tree(motion) => {
                let rows = &self.location.display.rows;
                let primary = rows.iter().position(|row| row.id == ids[current])?;
                let target = motion.target(rows, source, primary, repeat)?;
                ids.iter().position(|id| id == &rows[target].id)?
            }
            DataCommand::GotoFirst => count.map_or(0, |count| count.saturating_sub(1).min(last)),
            DataCommand::GotoLast => count.map_or(last, |count| count.saturating_sub(1).min(last)),
            DataCommand::PageHalfDown => current
                .saturating_add(page_scroll.as_ref().unwrap().distance())
                .min(last),
            _ => current.saturating_sub(page_scroll.as_ref().unwrap().distance()),
        };
        if let Some(page_scroll) = page_scroll {
            let row = self
                .location
                .display
                .rows
                .iter()
                .position(|row| row.id == ids[target])
                .unwrap();
            self.location.scroll = page_scroll.viewport_start(self.location.scroll, row, 5);
        }
        self.location.selection.primary = Some(ids[target].clone());
        if self.location.mode == ModeId::SELECT || command == DataCommand::ExtendLines {
            let anchor = self
                .location
                .selection
                .anchor
                .as_ref()
                .and_then(|id| ids.iter().position(|other| id == other))
                .unwrap_or(current);
            self.location.selection.selected =
                ids[anchor.min(target)..=anchor.max(target)].to_vec();
        } else {
            self.select_primary();
        }
        Some(())
    }

    fn select_primary(&mut self) {
        self.location.selection.selected =
            self.location.selection.primary.iter().cloned().collect();
        self.location.selection.anchor = self.location.selection.primary.clone();
    }
}

impl Session {
    pub(super) fn data_command(&mut self, id: ViewId, command: DataCommand) -> Result<()> {
        if !matches!(
            self.buffers[&self.client_state.views[&id].location.buffer],
            Buffer::Data { .. } | Buffer::Items { .. }
        ) {
            bail!("command requires an item buffer");
        }
        if command == DataCommand::GotoWord {
            anyhow::ensure!(
                id == self.client_state.focus,
                "item jump requires the focused view"
            );
            self.start_item_jump();
            return Ok(());
        }
        if command == DataCommand::SelectRegister {
            self.client_state.views.get_mut(&id).unwrap().register = RegisterInput::Selecting;
            return Ok(());
        }
        if command == DataCommand::Filter {
            anyhow::ensure!(
                id == self.client_state.focus,
                "item filter requires the focused view"
            );
            self.set_mode(id, ModeId::FILTER)?;
            return Ok(());
        }
        if command == DataCommand::Refresh {
            return self.dispatch(id, "refresh", Value::Null);
        }
        let source = if matches!(command, DataCommand::Tree(_))
            && let Some(kind) = self.command_buffer_kind(id)
            && let Some(runtime) = &self.scripts
        {
            runtime.page_data_source(kind)
        } else {
            PageDataSource::default()
        };
        let view = self.client_state.views.get_mut(&id).unwrap();
        let Some(change) = view.apply_item_selection(command, source) else {
            return Ok(());
        };
        self.dispatch(id, "select", serde_json::to_value(change)?)
    }
}

impl Session {
    fn start_item_jump(&mut self) {
        let view = self
            .client_state
            .views
            .get_mut(&self.client_state.focus)
            .unwrap();
        view.count.clear();
        view.jump = zess_ui::ItemJump::new(
            view.location
                .display
                .rows
                .iter()
                .skip(view.location.scroll)
                .take(view.viewport_height)
                .map(|row| row.id.as_str()),
        );
    }

    pub(super) fn item_jump_input(&mut self, key: &str) -> Result<()> {
        let view = self
            .client_state
            .views
            .get_mut(&self.client_state.focus)
            .unwrap();
        let target = match view.jump.take().unwrap().input(key) {
            zess_ui::JumpInput::Selected(target) => target,
            zess_ui::JumpInput::Waiting(jump) => {
                view.jump = Some(jump);
                return Ok(());
            }
            zess_ui::JumpInput::Cancelled => return Ok(()),
        };
        let ids = view.item_ids();
        let Some(target_index) = ids.iter().position(|id| id == &target) else {
            return Ok(());
        };
        if view.location.mode == ModeId::SELECT {
            let anchor = view
                .location
                .selection
                .anchor
                .as_ref()
                .and_then(|id| ids.iter().position(|other| other == id))
                .unwrap_or(target_index);
            view.location.selection.selected =
                ids[anchor.min(target_index)..=anchor.max(target_index)].to_vec();
        } else {
            view.location.selection.selected = vec![target.clone()];
            view.location.selection.anchor = Some(target.clone());
        }
        view.location.selection.primary = Some(target);
        view.location.scroll_mode = ScrollMode::FollowSelection;
        self.dispatch(
            self.client_state.focus,
            "select",
            serde_json::to_value(SelectionChange {
                navigation: Some(ItemNavigation::Jump),
            })?,
        )
    }
}
