use std::rc::Rc;

use zess_filter::{Case, Filter};
use zess_plugin::{HostRequest, ItemSelection, SearchCursor, SearchPage, SearchPageUpdate};
use zess_protocol::{CommandAction, resource::ResourceEvent};

use super::{Page, PageRows, Pages, filter::filter_query};

#[cfg(test)]
mod tests;

#[derive(Clone)]
struct VisitedPage {
    data: Rc<SearchPage>,
    primary: Option<String>,
}

#[derive(Clone)]
enum SearchLoad {
    First,
    Next(SearchCursor),
}

#[derive(Clone, Default)]
enum SearchState {
    #[default]
    Idle,
    Loading(Option<SearchLoad>),
    Failed(String),
}

#[derive(Clone, Default)]
pub(super) struct WorkspaceSearch {
    pages: Vec<VisitedPage>,
    active: usize,
    filter: Filter,
    state: SearchState,
}

impl WorkspaceSearch {
    pub(super) const fn filter(&self) -> &Filter {
        &self.filter
    }

    pub(super) fn resubscribe(&mut self) {
        if matches!(self.state, SearchState::Loading(_)) {
            self.state = SearchState::Idle;
        }
    }

    fn current(&self) -> Option<&SearchPage> {
        self.pages.get(self.active).map(|page| page.data.as_ref())
    }

    const fn loading(&self) -> bool {
        matches!(self.state, SearchState::Loading(_))
    }
}

impl Page {
    pub(super) fn invalidate_workspace_search(&mut self) {
        if matches!(self.rows, PageRows::WorkspaceSearch(_)) {
            self.rows = PageRows::default();
            self.display.rows.clear();
            self.display.loading = true;
            self.position.selection = ItemSelection::default();
            self.position.scroll = 0;
            self.measure_display();
        }
    }

    pub(super) fn receive_workspace_search(&mut self, update: SearchPageUpdate, height: u16) {
        if !matches!(self.rows, PageRows::WorkspaceSearch(_)) {
            let query = self
                .position
                .filter
                .as_ref()
                .map_or_else(Default::default, filter_query);
            self.rows = PageRows::WorkspaceSearch(WorkspaceSearch {
                filter: Filter::compile(&query, Case::Sensitive).unwrap_or_default(),
                ..WorkspaceSearch::default()
            });
        }
        let PageRows::WorkspaceSearch(search) = &mut self.rows else {
            unreachable!();
        };
        let page_changed = match update {
            SearchPageUpdate::Loading => {
                if !search.loading() {
                    search.state = SearchState::Loading(None);
                }
                false
            }
            SearchPageUpdate::Failed(error) => {
                search.state = SearchState::Failed(error);
                false
            }
            SearchPageUpdate::Ready(results) => {
                let previous = std::mem::take(&mut search.state);
                match previous {
                    SearchState::Loading(Some(SearchLoad::Next(start))) => {
                        if results.start.as_ref() == Some(&start) {
                            search.pages[search.active]
                                .primary
                                .clone_from(&self.position.selection.primary);
                            search.active += 1;
                            search.pages.push(VisitedPage {
                                data: Rc::new(results),
                                primary: None,
                            });
                            self.position.selection = ItemSelection::default();
                            self.position.scroll = 0;
                            true
                        } else {
                            search.state = SearchState::Loading(Some(SearchLoad::Next(start)));
                            false
                        }
                    }
                    SearchState::Loading(Some(SearchLoad::First)) => {
                        if results.start.is_some() {
                            search.state = SearchState::Loading(Some(SearchLoad::First));
                            false
                        } else {
                            search.pages = vec![VisitedPage {
                                data: Rc::new(results),
                                primary: None,
                            }];
                            search.active = 0;
                            true
                        }
                    }
                    _ if search.pages.is_empty() => {
                        search.pages.push(VisitedPage {
                            data: Rc::new(results),
                            primary: None,
                        });
                        true
                    }
                    _ => false,
                }
            }
        };
        if page_changed || search.pages.is_empty() {
            self.project_workspace_search(height);
        } else {
            self.update_search_header();
        }
    }

    pub(super) fn reveal_search_match(&mut self, primary: &str, height: u16) -> bool {
        let PageRows::WorkspaceSearch(search) = &mut self.rows else {
            return false;
        };
        let Some(index) = search.pages.iter().position(|page| {
            page.data
                .matches
                .iter()
                .any(|found| found.id() == primary && found.row(&search.filter).is_some())
        }) else {
            return false;
        };
        search.pages[search.active]
            .primary
            .clone_from(&self.position.selection.primary);
        search.active = index;
        self.project_workspace_search(height);
        true
    }

    fn update_search_header(&mut self) {
        let PageRows::WorkspaceSearch(search) = &self.rows else {
            unreachable!("a search projection owns its result pages");
        };
        let pattern = self.position.source.argument["pattern"]
            .as_str()
            .unwrap_or_default();
        self.display.loading = search.loading();
        self.display.header.clear();
        if let SearchState::Failed(error) = &search.state {
            self.display.header.push_str(error);
            self.display.header.push_str(" · ");
        }
        if let Some(current) = search.current() {
            current.append_header(&mut self.display.header, pattern, search.active);
        } else {
            self.display.header.push_str("workspace search:");
            self.display.header.push_str(pattern);
        }
    }

    fn project_workspace_search(&mut self, height: u16) {
        self.update_search_header();
        let PageRows::WorkspaceSearch(search) = &self.rows else {
            unreachable!("a search projection owns its result pages");
        };
        if let Some(current) = search.current() {
            self.display.rows = current
                .matches
                .iter()
                .filter_map(|found| found.row(&search.filter))
                .collect();
        } else {
            self.display.rows.clear();
        }
        self.position.selection.reconcile(&self.display.rows);
        self.position.scroll = self
            .position
            .selection
            .primary
            .as_ref()
            .and_then(|primary| self.display.rows.iter().position(|row| &row.id == primary))
            .map_or(0, |row| {
                zess_ui::scroll_with_margin(
                    self.position.scroll,
                    row,
                    self.item_rows(height).len(),
                    5,
                )
            });
        self.jump = None;
        self.measure_display();
    }

    pub(super) fn begin_workspace_search_refresh(&mut self) {
        if let PageRows::WorkspaceSearch(search) = &mut self.rows {
            search.state = SearchState::Loading(Some(SearchLoad::First));
            self.display.loading = true;
        }
    }
}

impl Pages {
    pub(super) fn apply_workspace_search_filter(&mut self, filter: &Filter) -> bool {
        let Some(page) = self.stack.last_mut() else {
            return false;
        };
        let PageRows::WorkspaceSearch(search) = &mut page.rows else {
            return false;
        };
        search.filter = filter.clone();
        page.position.selection = ItemSelection::default();
        page.project_workspace_search(self.height);
        true
    }

    pub(super) fn workspace_search_command(&mut self, name: &str) -> bool {
        let Some(name) = name.strip_prefix("workspace-search.") else {
            return false;
        };
        let Some(page) = self.stack.last_mut() else {
            return false;
        };
        let PageRows::WorkspaceSearch(search) = &mut page.rows else {
            return false;
        };
        match name {
            "open" => {
                let request = page
                    .position
                    .selection
                    .primary
                    .as_ref()
                    .and_then(|primary| {
                        search
                            .current()
                            .and_then(|page| {
                                page.matches.iter().find(|found| &found.id() == primary)
                            })
                            .map(|found| HostRequest::OpenFile {
                                path: found.path.clone(),
                                line: found.line,
                            })
                    });
                if let Some(request) = request
                    && let Some(target) = page.command_target(None)
                {
                    self.actions
                        .push(CommandAction::Request { target, request });
                }
            }
            "next-page" if !search.loading() => {
                if search.active + 1 < search.pages.len() {
                    search.pages[search.active]
                        .primary
                        .clone_from(&page.position.selection.primary);
                    search.active += 1;
                    search.state = SearchState::Idle;
                    page.position.selection = ItemSelection::default();
                    page.position.scroll = 0;
                    page.project_workspace_search(self.height);
                } else if let Some(start) = search.current().and_then(|page| page.next.clone()) {
                    search.state = SearchState::Loading(Some(SearchLoad::Next(start.clone())));
                    page.display.loading = true;
                    self.update(ResourceEvent::SearchNextPage { start });
                }
            }
            "previous-page" if !search.loading() && search.active > 0 => {
                search.active -= 1;
                search.state = SearchState::Idle;
                let primary = search.pages[search.active].primary.clone();
                page.position.selection = ItemSelection {
                    primary,
                    ..ItemSelection::default()
                };
                page.position.scroll = 0;
                page.project_workspace_search(self.height);
            }
            "previous-page" | "next-page" => {}
            _ => return false,
        }
        true
    }
}
