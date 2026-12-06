use anyhow::{Result, bail};
use zess_git::GitStatusRevision;
use zess_plugin::{FileBadges, PluginInput, PluginOutput, QueryWatch};
use zess_services::{QueryRequest, QueryResult};
use zess_ui::DisplayRow;

use super::{Event, Services, Task, browser, message};

#[cfg(test)]
mod tests;

#[derive(Default)]
enum State {
    #[default]
    Unloaded,
    Loading(Task),
    Ready,
}

#[derive(Default)]
pub(super) struct GitStatus {
    state: State,
    badges: FileBadges,
    shared_scan: Option<GitStatusRevision>,
}

impl GitStatus {
    pub(super) fn update(
        &mut self,
        services: &Services,
        event: Event,
        input: &PluginInput,
        enabled: bool,
        output: &mut PluginOutput,
    ) -> Result<()> {
        if !enabled || event == Event::ViewLeaving {
            output.changed |= !self.badges.is_empty();
            *self = Self::default();
            return Ok(());
        }
        let request = QueryRequest::GitDecorations {};
        output
            .watches
            .get_or_insert_default()
            .push(QueryWatch::GitStatus);
        let snapshot = services.borrow().git_worktree().cloned();
        if let Some(snapshot) = snapshot
            && self.shared_scan != Some(snapshot.scan)
        {
            self.update_badges(FileBadges::from_worktree(&snapshot.entries), output);
            self.shared_scan = Some(snapshot.scan);
            self.state = State::Ready;
            return Ok(());
        }
        if matches!(self.state, State::Unloaded)
            || matches!(event, Event::Refresh | Event::Init | Event::ViewEntered)
            || browser::changed(event, input, |watch| *watch == QueryWatch::GitStatus)
        {
            self.state = match Task::start(services, request) {
                Ok(task) => State::Loading(task),
                Err(error) => {
                    output
                        .requests
                        .push(message(&format!("Git status: {error:#}")));
                    State::Ready
                }
            };
        }
        if let State::Loading(task) = &mut self.state {
            match task.poll() {
                Ok(Some(QueryResult::GitDecorations {
                    entries,
                    path_warning,
                })) => {
                    if let Some(warning) = path_warning {
                        output
                            .requests
                            .push(message(&format!("Git status: {warning}")));
                    }
                    let mut badges = FileBadges::default();
                    for entry in entries {
                        badges.insert(
                            &entry.path,
                            entry.original_path.as_deref(),
                            entry.status,
                            entry.staging_status,
                        );
                    }
                    self.update_badges(badges, output);
                    self.state = State::Ready;
                }
                Ok(Some(_)) => bail!("Git decorations query returned another kind of result"),
                Ok(None) => {}
                Err(error) => {
                    self.state = State::Ready;
                    output
                        .requests
                        .push(message(&format!("Git status: {error:#}")));
                }
            }
        }
        Ok(())
    }

    fn update_badges(&mut self, badges: FileBadges, output: &mut PluginOutput) {
        output.changed |= self.badges != badges;
        self.badges = badges;
    }

    pub(super) const fn loading(&self) -> bool {
        matches!(self.state, State::Loading(_))
    }

    pub(super) const fn badges(&self) -> &FileBadges {
        &self.badges
    }

    pub(super) const fn shared_scan(&self) -> Option<GitStatusRevision> {
        self.shared_scan
    }

    pub(super) fn decorate(&self, row: &mut DisplayRow, directory: bool) {
        if let Some(badge) = self.badges.get(&row.id, directory) {
            badge.decorate(row);
        }
    }
}
