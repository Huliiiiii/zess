use std::collections::BTreeMap;

use anyhow::Result;
use zess_filter::{Case, Filter};
use zess_plugin::{
    BufferId, BufferPlugin, BufferPluginHandle, HostRequest, ModeId, PluginInput, PluginOutput,
    PluginRegistrar, SearchCursor, SearchPage, SearchPageUpdate, ViewId,
};
use zess_services::{QueryRequest, QueryResult};
use zess_ui::Display;

use super::{Event, Services, browser};

const KIND: &str = "workspace-search";

struct PagePosition {
    start: Option<SearchCursor>,
    selected: Option<String>,
}

enum PageChange {
    First,
    Next(SearchCursor),
    Previous,
}

enum SearchState {
    Idle,
    Running {
        task: browser::Task,
        change: PageChange,
    },
    Failed(anyhow::Error),
}

struct SearchView {
    pattern: String,
    state: SearchState,
    filter: Filter,
    page: Option<SearchPage>,
    previous_pages: Vec<PagePosition>,
}

impl SearchView {
    fn request_page(
        &mut self,
        services: &Services,
        event: Event,
        input: &PluginInput,
    ) -> Result<()> {
        if matches!(event, Event::Init | Event::Refresh)
            || (matches!(
                event,
                Event::ViewEntered | Event::ViewCloned | Event::Navigate
            ) && self.page.is_none()
                && matches!(self.state, SearchState::Idle))
        {
            self.start(services, PageChange::First);
        } else if !matches!(self.state, SearchState::Running { .. }) {
            match event {
                Event::NextPage => {
                    let start = match &input.resource_argument {
                        Some(zess_plugin::ResourceArgument::SearchNextPage(start)) => {
                            Some(start.clone())
                        }
                        _ => match input.argument.get("start") {
                            Some(start) => Some(serde_json::from_value(start.clone())?),
                            None => self.page.as_ref().and_then(|page| page.next.clone()),
                        },
                    };
                    if let Some(start) = start {
                        self.start(services, PageChange::Next(start));
                    }
                }
                Event::PreviousPage if !self.previous_pages.is_empty() => {
                    self.start(services, PageChange::Previous);
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn start(&mut self, services: &Services, change: PageChange) {
        let start = match &change {
            PageChange::First => None,
            PageChange::Next(start) => Some(start.clone()),
            PageChange::Previous => self
                .previous_pages
                .last()
                .and_then(|page| page.start.clone()),
        };
        self.state = match browser::Task::start(
            services,
            QueryRequest::Search {
                pattern: self.pattern.clone(),
                start,
            },
        ) {
            Ok(task) => SearchState::Running { task, change },
            Err(error) => SearchState::Failed(error),
        };
    }

    fn poll(&mut self, input: &PluginInput, output: &mut PluginOutput) -> Result<()> {
        let SearchState::Running { task, change } = &mut self.state else {
            return Ok(());
        };
        match task.poll() {
            Ok(Some(QueryResult::Search { matches, next })) => {
                let start = match change {
                    PageChange::First => {
                        self.previous_pages.clear();
                        None
                    }
                    PageChange::Next(start) => {
                        let previous = self.page.take();
                        self.previous_pages.push(PagePosition {
                            start: previous.and_then(|page| page.start),
                            selected: input.view_selection().primary.clone(),
                        });
                        Some(start.clone())
                    }
                    PageChange::Previous => {
                        let position = self
                            .previous_pages
                            .pop()
                            .expect("a previous page is available");
                        output.selection = Some(browser::single(position.selected));
                        position.start
                    }
                };
                self.page = Some(SearchPage {
                    start,
                    matches,
                    next,
                });
                self.state = SearchState::Idle;
            }
            Ok(Some(_)) => anyhow::bail!("workspace search returned an unexpected result"),
            Ok(None) => {}
            Err(error) => self.state = SearchState::Failed(error),
        }
        Ok(())
    }

    fn display(&self, event: Event, input: &PluginInput, output: &mut PluginOutput) -> Display {
        let mut display = Display {
            title: "Workspace search".into(),
            ..Display::default()
        };
        if let Some(page) = &self.page {
            for found in &page.matches {
                let Some(row) = found.row(&self.filter) else {
                    continue;
                };
                if event == Event::Open
                    && input.selection.primary.as_deref() == Some(row.id.as_str())
                {
                    output.requests.push(HostRequest::OpenFile {
                        path: found.path.clone(),
                        line: found.line,
                    });
                }
                display.rows.push(row);
            }
        }
        output.workspace_search = match &self.state {
            SearchState::Idle => self.page.clone().map(SearchPageUpdate::Ready),
            SearchState::Running { .. } => {
                display.loading = true;
                output.requests.push(HostRequest::Schedule { after_ms: 50 });
                Some(SearchPageUpdate::Loading)
            }
            SearchState::Failed(error) => {
                let failure = format!("{error:#}");
                display.header.push_str(&failure);
                display.header.push_str(" · ");
                Some(SearchPageUpdate::Failed(failure))
            }
        };
        if let Some(page) = &self.page {
            page.append_header(
                &mut display.header,
                &self.pattern,
                self.previous_pages.len(),
            );
        } else {
            display.header.push_str("workspace search:");
            display.header.push_str(&self.pattern);
        }
        display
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
    fn update(
        &mut self,
        input: &PluginInput,
        _: &mut dyn zess_plugin::PluginHost,
    ) -> Result<PluginOutput> {
        let event = Event::parse(&input.event);
        let key = (input.buffer_id, input.view_id);
        if !self.views.contains_key(&key) {
            let (pattern, filter) = match event {
                Event::Init | Event::ViewEntered | Event::Navigate => {
                    (input.argument["pattern"].as_str(), Filter::default())
                }
                Event::ViewCloned => input.argument["source_view"]
                    .as_u64()
                    .and_then(|source| self.views.get(&(input.buffer_id, source)))
                    .map_or_else(
                        || (None, Filter::default()),
                        |view| (Some(view.pattern.as_str()), view.filter.clone()),
                    ),
                _ => (None, Filter::default()),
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
        view.request_page(&self.services, event, input)?;
        if event == Event::FilterChanged {
            view.filter = input
                .query
                .as_ref()
                .map(|query| Filter::compile(query, Case::Sensitive))
                .transpose()?
                .unwrap_or_default();
        }
        let mut output = PluginOutput::default();
        if event != Event::Open {
            view.poll(input, &mut output)?;
        }
        let display = view.display(event, input, &mut output);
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
        "Go to next page of matches",
        &["]", "s"],
    );
    browser::bind_event(
        registry,
        KIND,
        "previous-page",
        "Go to previous page of matches",
        &["[", "s"],
    );
    registry.binding(KIND, "normal", &["Esc"], "workspace.search.close");
}
