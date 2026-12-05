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
        if !self.location.filter.is_empty() {
            if help.is_some() {
                self.location.display.rows = filter_help_rows(&display.rows, &self.location.filter);
            } else {
                let visible = display
                    .rows
                    .iter()
                    .filter(|row| self.location.filter.is_match(&row.text))
                    .map(|row| row.id.as_str())
                    .collect::<HashSet<_>>();
                self.location
                    .display
                    .rows
                    .retain(|row| visible.contains(row.id.as_str()));
            }
            for row in &mut self.location.display.rows {
                if !row.id.is_empty() {
                    row.matches = self.location.filter.match_ranges(&row.text);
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
            return self.start_item_jump();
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
        let view = self.client_state.views.get_mut(&id).unwrap();
        view.jump = None;
        view.location.scroll_mode = ScrollMode::FollowSelection;
        let count = std::mem::take(&mut view.count).value();
        let repeat = count.unwrap_or(1).max(1);
        view.reconcile_selection();
        let ids = view.item_ids();
        if ids.is_empty()
            && !matches!(
                command,
                DataCommand::SelectMode
                    | DataCommand::Escape
                    | DataCommand::KeepPrimary
                    | DataCommand::SelectAll
            )
        {
            return Ok(());
        }
        let current = view
            .location
            .selection
            .primary
            .as_ref()
            .and_then(|id| ids.iter().position(|other| id == other))
            .unwrap_or(0);
        let last = ids.len().saturating_sub(1);
        let page_scroll = match command {
            DataCommand::PageHalfDown => Some(zess_ui::HalfPageScroll::new(
                view.viewport_height,
                repeat,
                zess_ui::ScrollDirection::Down,
            )),
            DataCommand::PageHalfUp => Some(zess_ui::HalfPageScroll::new(
                view.viewport_height,
                repeat,
                zess_ui::ScrollDirection::Up,
            )),
            _ => None,
        };
        match command {
            DataCommand::SelectMode => {
                if view.location.mode == ModeId::SELECT {
                    view.location.mode = ModeId::NORMAL;
                } else {
                    view.location.mode = ModeId::SELECT;
                    view.location.selection.anchor = view.location.selection.primary.clone();
                }
            }
            DataCommand::Escape | DataCommand::KeepPrimary => {
                view.location.mode = ModeId::NORMAL;
                view.select_primary();
            }
            DataCommand::CopySelectionDown => {
                let next = ids[(current + 1).min(last)].clone();
                if !view.location.selection.selected.contains(&next) {
                    view.location.selection.selected.push(next.clone());
                }
                view.location.selection.primary = Some(next.clone());
                view.location.selection.anchor = Some(next);
            }
            DataCommand::SelectAll => view.location.selection.selected = ids.clone(),
            DataCommand::MoveDown
            | DataCommand::MoveUp
            | DataCommand::GotoFirst
            | DataCommand::GotoLast
            | DataCommand::PageHalfDown
            | DataCommand::PageHalfUp
            | DataCommand::ExtendLines => {
                let target = match command {
                    DataCommand::MoveDown | DataCommand::ExtendLines => {
                        current.saturating_add(repeat).min(last)
                    }
                    DataCommand::MoveUp => current.saturating_sub(repeat),
                    DataCommand::GotoFirst => {
                        count.map_or(0, |count| count.saturating_sub(1).min(last))
                    }
                    DataCommand::GotoLast => {
                        count.map_or(last, |count| count.saturating_sub(1).min(last))
                    }
                    DataCommand::PageHalfDown => current
                        .saturating_add(page_scroll.as_ref().unwrap().distance())
                        .min(last),
                    _ => current.saturating_sub(page_scroll.as_ref().unwrap().distance()),
                };
                if let Some(page_scroll) = page_scroll {
                    let row = view
                        .location
                        .display
                        .rows
                        .iter()
                        .position(|row| row.id == ids[target])
                        .unwrap();
                    view.location.scroll = page_scroll.viewport_start(view.location.scroll, row, 5);
                }
                view.location.selection.primary = Some(ids[target].clone());
                if view.location.mode == ModeId::SELECT || command == DataCommand::ExtendLines {
                    let anchor = view
                        .location
                        .selection
                        .anchor
                        .as_ref()
                        .and_then(|id| ids.iter().position(|other| id == other))
                        .unwrap_or(current);
                    view.location.selection.selected =
                        ids[anchor.min(target)..=anchor.max(target)].to_vec();
                } else {
                    view.select_primary();
                }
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
            | DataCommand::PageHalfDown
            | DataCommand::PageHalfUp => Some(ItemNavigation::Jump),
            _ => None,
        };
        self.dispatch(
            id,
            "select",
            serde_json::to_value(SelectionChange { navigation })?,
        )
    }
}

impl Session {
    fn start_item_jump(&mut self) -> Result<()> {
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
        Ok(())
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
        view.location.selection.primary = Some(target.clone());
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
