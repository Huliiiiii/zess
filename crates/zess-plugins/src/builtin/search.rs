use std::collections::BTreeMap;

use anyhow::Result;
use zess_filter::{Case, Filter};
use zess_plugin::{
    BufferId, BufferPlugin, BufferPluginHandle, HostRequest, ModeId, PluginInput, PluginOutput,
    PluginRegistrar, ViewId,
};
use zess_services::{QueryRequest, QueryResult, SearchCursor, SearchMatch};
use zess_ui::{Display, DisplayRow};

use super::{Event, Services, browser};

const KIND: &str = "workspace-search";

#[derive(Default)]
struct PagePosition {
    start: Option<SearchCursor>,
    selected: Option<String>,
}

struct Page {
    position: PagePosition,
    matches: Vec<SearchMatch>,
    next: Option<SearchCursor>,
}

enum PageChange {
    First,
    Next,
    Previous,
}

enum SearchState {
    Idle,
    Running {
        task: browser::Task,
        change: PageChange,
    },
    Failed(String),
}

struct SearchView {
    pattern: String,
    state: SearchState,
    filter: Option<Filter>,
    page: Option<Page>,
    previous_pages: Vec<PagePosition>,
}

impl SearchView {
    fn start(&mut self, services: &Services, change: PageChange) -> Result<()> {
        let start = match change {
            PageChange::First => None,
            PageChange::Next => self.page.as_ref().unwrap().next.clone(),
            PageChange::Previous => self.previous_pages.last().unwrap().start.clone(),
        };
        let task = browser::Task::start(
            services,
            QueryRequest::Search {
                pattern: self.pattern.clone(),
                start,
            },
        )?;
        self.state = SearchState::Running { task, change };
        Ok(())
    }

    fn poll(&mut self, input: &PluginInput, output: &mut PluginOutput) -> Result<()> {
        let SearchState::Running { task, change } = &mut self.state else {
            return Ok(());
        };
        match task.poll() {
            Ok(Some(QueryResult::Search { matches, next })) => {
                let position = match change {
                    PageChange::First => {
                        self.previous_pages.clear();
                        PagePosition::default()
                    }
                    PageChange::Next => {
                        let mut previous = self.page.take().unwrap();
                        previous
                            .position
                            .selected
                            .clone_from(&input.view_selection().primary);
                        self.previous_pages.push(previous.position);
                        PagePosition {
                            start: previous.next,
                            selected: None,
                        }
                    }
                    PageChange::Previous => {
                        let mut position = self.previous_pages.pop().unwrap();
                        output.selection = Some(browser::single(position.selected.take()));
                        position
                    }
                };
                self.page = Some(Page {
                    position,
                    matches,
                    next,
                });
                self.state = SearchState::Idle;
            }
            Ok(Some(_)) => anyhow::bail!("workspace search returned an unexpected result"),
            Ok(None) => {}
            Err(error) => self.state = SearchState::Failed(error.to_string()),
        }
        Ok(())
    }
}

pub(super) struct Search {
    services: Services,
    views: BTreeMap<(BufferId, ViewId), SearchView>,
}

impl Search {
    pub(super) const fn new(services: Services) -> Self {
        Self {
            services,
            views: BTreeMap::new(),
        }
    }
}

impl BufferPlugin for Search {
    fn update(&mut self, input: &PluginInput) -> Result<PluginOutput> {
        let event = Event::parse(&input.event);
        let key = (input.buffer_id, input.view_id);
        if !self.views.contains_key(&key) {
            let (pattern, filter) = match event {
                Event::Init | Event::ViewEntered | Event::Navigate => {
                    (input.argument["pattern"].as_str(), None)
                }
                Event::ViewCloned => input.argument["source_view"]
                    .as_u64()
                    .and_then(|source| self.views.get(&(input.buffer_id, source)))
                    .map_or((None, None), |view| {
                        (Some(view.pattern.as_str()), view.filter.clone())
                    }),
                _ => (None, None),
            };
            let Some(pattern) = pattern else {
                return Ok(PluginOutput::default());
            };
            self.views.insert(
                key,
                SearchView {
                    pattern: pattern.into(),
                    state: SearchState::Idle,
                    filter,
                    page: None,
                    previous_pages: Vec::new(),
                },
            );
        }
        let view = self.views.get_mut(&key).unwrap();
        if event == Event::ViewLeaving {
            view.state = SearchState::Idle;
            return Ok(PluginOutput::default());
        }
        if matches!(event, Event::Init | Event::Refresh)
            || (matches!(
                event,
                Event::ViewEntered | Event::ViewCloned | Event::Navigate
            ) && view.page.is_none()
                && matches!(view.state, SearchState::Idle))
        {
            view.start(&self.services, PageChange::First)?;
        } else if !matches!(view.state, SearchState::Running { .. }) {
            match event {
                Event::NextPage if view.page.as_ref().is_some_and(|page| page.next.is_some()) => {
                    view.start(&self.services, PageChange::Next)?;
                }
                Event::PreviousPage if !view.previous_pages.is_empty() => {
                    view.start(&self.services, PageChange::Previous)?;
                }
                _ => {}
            }
        }
        if event == Event::FilterChanged {
            view.filter = input
                .query
                .as_ref()
                .map(|query| Filter::compile(query, Case::Sensitive))
                .transpose()?;
        }
        let mut output = PluginOutput::default();
        if event != Event::Open {
            view.poll(input, &mut output)?;
        }
        let mut display = Display {
            title: "Workspace search".into(),
            header: format!("workspace search:{}", view.pattern),
            ..Display::default()
        };
        match &view.state {
            SearchState::Idle => {}
            SearchState::Running { .. } => {
                display.loading = true;
                output.requests.push(HostRequest::Schedule { after_ms: 50 });
            }
            SearchState::Failed(error) => {
                display.header = format!("{error} · {}", display.header);
            }
        }
        if let Some(page) = &view.page {
            let has_previous = !view.previous_pages.is_empty();
            let has_next = page.next.is_some();
            if has_previous || has_next {
                display.header = format!(
                    "Page {} · {} matches{}{} · {}",
                    view.previous_pages.len() + 1,
                    page.matches.len(),
                    if has_previous {
                        " · Previous page"
                    } else {
                        ""
                    },
                    if has_next { " · Next page" } else { "" },
                    display.header,
                );
            } else if page.matches.is_empty() {
                display.header.push_str(" · No matches");
            }
            for found in &page.matches {
                let text = format!(
                    "{}:{}  {}",
                    found.path.escape_debug(),
                    found.line + 1,
                    found.text
                );
                if view
                    .filter
                    .as_ref()
                    .is_some_and(|filter| !filter.is_match(&text))
                {
                    continue;
                }
                let id = format!("{}:{}", found.path, found.line);
                if event == Event::Open && input.selection.primary.as_deref() == Some(id.as_str()) {
                    output.requests.push(HostRequest::OpenFile {
                        path: found.path.clone(),
                        line: found.line,
                    });
                }
                display.rows.push(DisplayRow {
                    id,
                    text,
                    ..DisplayRow::default()
                });
            }
        }
        if event == Event::FilterChanged {
            output.selection = Some(browser::single(
                display.rows.first().map(|row| row.id.clone()),
            ));
        }
        output.display = Some(display);
        browser::reconcile(input, &mut output);
        Ok(output)
    }

    fn remove_buffer_view(&mut self, buffer: BufferId, view: ViewId) {
        self.views.remove(&(buffer, view));
    }

    fn remove_view(&mut self, id: ViewId) {
        self.views.retain(|(_, view), _| *view != id);
    }

    fn remove_buffer(&mut self, id: BufferId) {
        self.views.retain(|(buffer, _), _| *buffer != id);
    }
}

pub(super) fn register(registry: &mut dyn PluginRegistrar, backend: &BufferPluginHandle) {
    registry.scope(KIND, "Workspace search");
    registry.buffer(KIND, backend.clone());
    registry.mode_id(KIND, ModeId::FILTER);
    browser::bind_event(registry, KIND, "open", "Open selected match", &["Enter"]);
    browser::bind_event(
        registry,
        KIND,
        "next-page",
        "Next page of matches",
        &["]", "s"],
    );
    browser::bind_event(
        registry,
        KIND,
        "previous-page",
        "Previous page of matches",
        &["[", "s"],
    );
    registry.binding(KIND, "normal", &["Esc"], "workspace.search.close");
}
