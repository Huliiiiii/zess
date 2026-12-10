use anyhow::{Context, Result, bail};
use std::time::Instant;
use zess_plugin::{
    HostRequest, ItemSelection, PluginInput, PluginOutput, PreviewContent, PreviewLayout,
    PreviewPane, QueryChanges, QueryWatch,
};
use zess_ui::{ColumnAlignment, DisplayRow};

use super::{
    Event, Services,
    schedule::{NavigationDebounce, QueryState},
};
use zess_plugin::PluginRegistrar;
use zess_services::{DirectoryEntryKind, QueryPoll, QueryRequest, QueryResult, QueryTask};

#[cfg(test)]
mod tests;

pub(super) struct Task {
    services: Services,
    query: QueryTask,
}

impl Task {
    pub(super) fn start(services: &Services, request: QueryRequest) -> Result<Self> {
        let query = services.borrow_mut().start_query(request)?;
        Ok(Self {
            services: services.clone(),
            query,
        })
    }

    pub(super) fn cache_filesystem_read(
        services: &Services,
        request: QueryRequest,
    ) -> Result<Self> {
        let query = services
            .borrow_mut()
            .start_retained_filesystem_read(request)?;
        Ok(Self {
            services: services.clone(),
            query,
        })
    }

    pub(super) fn poll(&mut self) -> Result<Option<QueryResult>> {
        match self.services.borrow_mut().poll_query(&mut self.query)? {
            QueryPoll::Pending => Ok(None),
            QueryPoll::Ready(result) => result.map(Some),
        }
    }

    pub(super) fn status_progress(&self) -> Result<Option<zess_git::GitWorktreeSnapshot>> {
        self.services.borrow_mut().status_progress(&self.query)
    }
}

pub(super) fn changed(
    event: Event,
    input: &PluginInput,
    matches: impl Fn(&QueryWatch) -> bool,
) -> bool {
    if event != Event::FsChanged {
        return false;
    }
    match &input.query_changes {
        Some(QueryChanges::Watched(watches)) => watches.iter().any(matches),
        Some(QueryChanges::All) | None => true,
    }
}

pub(super) fn single(id: Option<String>) -> ItemSelection {
    ItemSelection {
        primary: id.clone(),
        selected: id.iter().cloned().collect(),
        anchor: id,
    }
}

pub(super) fn reconcile(input: &PluginInput, output: &mut PluginOutput) {
    let rows = &output.display.as_ref().unwrap().rows;
    let mut selection = output
        .selection
        .take()
        .unwrap_or_else(|| input.view_selection().clone());
    if rows
        .iter()
        .any(|row| Some(&row.id) == selection.primary.as_ref())
    {
        selection
            .selected
            .retain(|id| rows.iter().any(|row| &row.id == id));
        if !rows
            .iter()
            .any(|row| Some(&row.id) == selection.anchor.as_ref())
        {
            selection.anchor = selection.primary.clone();
        }
    } else {
        selection = single(rows.first().map(|row| row.id.clone()));
    }
    output.selection = Some(selection);
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct PreviewQuery {
    pub request: QueryRequest,
    pub path: String,
}

struct PreviewUpdate {
    path: String,
    content: PreviewContent,
    focus: bool,
}

struct PublishedPreview {
    query: PreviewQuery,
    content: PreviewContent,
}

#[derive(Default)]
pub(super) struct Browser {
    state: QueryState<PreviewQuery>,
    navigation: NavigationDebounce,
    static_preview: Option<String>,
    preview: Option<PublishedPreview>,
    initialized: bool,
    focus_on_ready: bool,
}

impl Browser {
    pub(super) fn cloned() -> Self {
        Self {
            initialized: true,
            ..Self::default()
        }
    }

    pub(super) fn leave(&mut self) {
        self.state = QueryState::default();
        self.navigation = NavigationDebounce::default();
        self.static_preview = None;
        self.focus_on_ready = false;
    }

    pub(super) fn defer(&mut self, event: Event, input: &PluginInput) -> Result<()> {
        if event == Event::ViewLeaving {
            self.leave();
            return Ok(());
        }
        let now = Instant::now();
        if self.navigation.update(event, input, now)?.is_some() && event != Event::Preview {
            self.focus_on_ready = false;
        }
        self.state.defer(self.navigation.quiet_until(now));
        Ok(())
    }

    pub(super) fn invalidate(&mut self, query: Option<PreviewQuery>) {
        self.state = match query {
            Some(query) => QueryState::Waiting {
                query,
                ready_at: self.navigation.quiet_until(Instant::now()),
            },
            None => QueryState::default(),
        };
    }

    pub(super) const fn pending(&self) -> bool {
        !matches!(self.state, QueryState::Idle { .. })
    }

    pub(super) fn take_focus_request(&mut self) -> bool {
        std::mem::take(&mut self.focus_on_ready)
    }

    pub(super) fn idle(
        &mut self,
        services: &Services,
        event: Event,
        input: &PluginInput,
        output: &mut PluginOutput,
    ) -> Result<()> {
        self.static_preview = None;
        self.advance(services, event, input, output, None, Instant::now())?;
        self.focus_on_ready = false;
        Ok(())
    }

    pub(super) fn show_content(
        &mut self,
        services: &Services,
        event: Event,
        input: &PluginInput,
        output: &mut PluginOutput,
        path: &str,
        content: impl FnOnce() -> PreviewContent,
    ) -> Result<()> {
        self.advance(services, event, input, output, None, Instant::now())?;
        self.focus_on_ready = false;
        if event == Event::ViewLeaving {
            return Ok(());
        }
        if self.static_preview.as_deref() == Some(path)
            && !matches!(
                event,
                Event::Preview
                    | Event::Refresh
                    | Event::FsChanged
                    | Event::ViewEntered
                    | Event::ViewCloned
            )
            && input.event != "render"
            && !output.changed
        {
            return Ok(());
        }
        self.static_preview = Some(path.into());
        output.requests.push(HostRequest::Preview {
            path: path.into(),
            content: content(),
            focus: event == Event::Preview,
        });
        Ok(())
    }

    pub(super) fn update(
        &mut self,
        services: &Services,
        event: Event,
        input: &PluginInput,
        output: &mut PluginOutput,
        query: Option<PreviewQuery>,
    ) -> Result<()> {
        self.static_preview = None;
        if let Some(preview) =
            self.advance(services, event, input, output, query, Instant::now())?
        {
            output.requests.push(HostRequest::Preview {
                path: preview.path,
                content: preview.content,
                focus: preview.focus,
            });
            self.focus_on_ready = false;
        }
        Ok(())
    }

    pub(super) fn update_surface(
        &mut self,
        services: &Services,
        event: Event,
        input: &PluginInput,
        output: &mut PluginOutput,
        query: Option<PreviewQuery>,
    ) -> Result<()> {
        self.static_preview = None;
        if let Some(preview) =
            self.advance(services, event, input, output, query, Instant::now())?
        {
            output.requests.push(HostRequest::PreviewGroup {
                panes: vec![PreviewPane::Surface {
                    id: "main".into(),
                    path: preview.path,
                    content: preview.content,
                    header: String::new(),
                    loading: false,
                }],
                layout: PreviewLayout::Rows,
                focus: false,
            });
            self.focus_on_ready = false;
        }
        if self.pending() {
            output.display.as_mut().unwrap().loading = true;
        }
        Ok(())
    }

    pub(super) fn keep_surface(
        &mut self,
        services: &Services,
        event: Event,
        input: &PluginInput,
        output: &mut PluginOutput,
    ) -> Result<()> {
        self.update_surface(services, event, input, output, self.state.query().cloned())
    }

    pub(super) fn pane(
        &mut self,
        services: &Services,
        event: Event,
        input: &PluginInput,
        output: &mut PluginOutput,
        query: Option<PreviewQuery>,
        mut pane: PreviewPane,
    ) -> Result<Option<PreviewPane>> {
        self.static_preview = None;
        self.advance(services, event, input, output, query, Instant::now())?;
        if event == Event::ViewLeaving {
            return Ok(None);
        }
        let PreviewPane::View {
            content,
            path,
            loading,
            ..
        } = &mut pane
        else {
            anyhow::bail!("interactive preview requires a view pane");
        };
        if let Some(published) = &self.preview {
            *content = published.content.clone();
        }
        *path = self
            .preview
            .as_ref()
            .map_or_else(Default::default, |published| published.query.path.clone());
        *loading = !matches!(self.state, QueryState::Idle { .. })
            || (self.state.query().is_none()
                && output
                    .display
                    .as_ref()
                    .is_some_and(|display| display.loading));
        Ok(Some(pane))
    }

    fn advance(
        &mut self,
        services: &Services,
        event: Event,
        input: &PluginInput,
        output: &mut PluginOutput,
        query: Option<PreviewQuery>,
        now: Instant,
    ) -> Result<Option<PreviewUpdate>> {
        let mut preview = None;
        if event == Event::ViewLeaving {
            self.leave();
            output.watches = Some(Vec::new());
            return Ok(None);
        }
        let ready_at = self.navigation.update(event, input, now)?;
        let navigation = ready_at.is_some() && event != Event::Preview;
        if navigation {
            self.focus_on_ready = false;
        }
        if !self.initialized {
            preview = Some(PreviewUpdate {
                path: String::new(),
                content: PreviewContent::Unsupported {
                    message: String::new(),
                },
                focus: false,
            });
            self.initialized = true;
        }
        self.select_query(event, input, query, now, ready_at)?;
        if self.state.query().is_none()
            && !output
                .display
                .as_ref()
                .is_some_and(|display| display.loading)
            && self.preview.take().is_some()
        {
            preview = Some(PreviewUpdate {
                path: String::new(),
                content: PreviewContent::Directory {
                    rows: Vec::new(),
                    column_alignment: ColumnAlignment::default(),
                },
                focus: false,
            });
        }
        if let Some(ready_at) = ready_at
            && ready_at > now
        {
            self.state.defer(ready_at);
        }
        if let QueryState::Waiting {
            ready_at: deadline, ..
        } = &mut self.state
            && let Some(ready_at) = ready_at
        {
            *deadline = ready_at;
        }
        if let Some(update) = self.poll_preview(services, now)? {
            preview = Some(update);
        }
        if event == Event::Preview {
            self.focus_on_ready = true;
            if matches!(self.state, QueryState::Idle { .. })
                && let Some(published) = &self.preview
                && Some(&published.query) == self.state.query()
            {
                preview = Some(PreviewUpdate {
                    path: published.query.path.clone(),
                    content: published.content.clone(),
                    focus: true,
                });
            }
        }
        if let Some(after_ms) = self.state.next_poll_delay(now) {
            output.requests.push(HostRequest::Schedule { after_ms });
        }
        if let Some(query) = if matches!(self.state, QueryState::Waiting { .. }) {
            self.preview.as_ref().map(|preview| &preview.query)
        } else {
            self.state.query()
        } {
            let watch = query
                .request
                .watch()
                .expect("the preview read has an observable source");
            output.watches.get_or_insert_default().push(watch);
        }
        Ok(preview)
    }
    fn select_query(
        &mut self,
        event: Event,
        input: &PluginInput,
        query: Option<PreviewQuery>,
        now: Instant,
        ready_at: Option<Instant>,
    ) -> Result<()> {
        let immediate = ready_at == Some(now);
        let invalidated = event == Event::Refresh
            || (event == Event::FsChanged
                && matches!(self.state, QueryState::Idle { .. })
                && query.as_ref().is_some_and(|query| {
                    let watch = query.request.watch();
                    changed(event, input, |changed| Some(changed) == watch.as_ref())
                }));
        let changed = query.as_ref() != self.state.query();
        if changed || invalidated {
            let initial_selection =
                self.state.query().is_none() && input.view_selection().primary.is_none();
            if changed {
                self.focus_on_ready = false;
            }
            self.state = if let Some(query) = query {
                QueryState::Waiting {
                    query,
                    ready_at: if event == Event::Refresh || immediate {
                        now
                    } else if let Some(ready_at) = ready_at {
                        ready_at
                    } else if invalidated || initial_selection {
                        self.navigation.quiet_until(now)
                    } else {
                        now.checked_add(input.preview_debounce)
                            .context("preview debounce exceeds the supported time range")?
                    },
                }
            } else {
                QueryState::default()
            };
        }
        Ok(())
    }

    fn poll_preview(&mut self, services: &Services, now: Instant) -> Result<Option<PreviewUpdate>> {
        let cached = if let QueryState::Waiting { query, .. } = &self.state {
            services.borrow_mut().cached_query(&query.request)?
        } else {
            None
        };
        if cached.is_none()
            && let QueryState::Waiting { query, ready_at } = &self.state
            && *ready_at <= now
        {
            let task = if matches!(query.request, QueryRequest::Preview { .. }) {
                Task::cache_filesystem_read(services, query.request.clone())?
            } else {
                Task::start(services, query.request.clone())?
            };
            self.state = QueryState::Running {
                query: query.clone(),
                task,
            };
        }
        let result = if let Some(value) = cached {
            Some(Ok(value))
        } else if let QueryState::Running { task, .. } = &mut self.state {
            task.poll().transpose()
        } else {
            None
        };
        let Some(result) = result else {
            return Ok(None);
        };
        let query = self
            .state
            .query()
            .expect("a preview result belongs to the current query")
            .clone();
        self.state = QueryState::Idle {
            query: Some(query.clone()),
        };
        let content = match result {
            Ok(value) => decode_preview(value)?,
            Err(error) => PreviewContent::Unsupported {
                message: format!("{error:#}"),
            },
        };
        let preview = PreviewUpdate {
            path: query.path.clone(),
            content: content.clone(),
            focus: self.focus_on_ready,
        };
        self.preview = Some(PublishedPreview { query, content });
        Ok(Some(preview))
    }
}

fn decode_preview(value: QueryResult) -> Result<PreviewContent> {
    Ok(match value {
        QueryResult::Directory {
            entries,
            path_warning,
            ..
        } => {
            let mut rows = Vec::new();
            if let Some(text) = path_warning {
                rows.push(DisplayRow {
                    text,
                    style: "warning".into(),
                    ..DisplayRow::default()
                });
            }
            rows.extend(entries.into_iter().map(|entry| DisplayRow {
                id: entry.path,
                text: entry.name,
                style: if entry.kind == DirectoryEntryKind::Directory {
                    "directory".into()
                } else {
                    String::new()
                },
                depth: 0,
                ..DisplayRow::default()
            }));
            PreviewContent::Directory {
                rows,
                column_alignment: ColumnAlignment::default(),
            }
        }
        QueryResult::Snapshot { snapshot } => PreviewContent::Snapshot { snapshot },
        QueryResult::Unsupported { message } => PreviewContent::Unsupported { message },
        QueryResult::Text {
            mut text,
            truncated,
            ..
        } => {
            if truncated {
                text.push_str("\n… Preview truncated\n");
            }
            PreviewContent::Text { text }
        }
        QueryResult::Diff { text, .. } => PreviewContent::Diff { text },
        QueryResult::GitDiff { diff } => PreviewContent::GitDiff { diff },
        _ => bail!("query did not return preview content"),
    })
}

pub(super) fn register_buffer_command(
    registry: &mut dyn PluginRegistrar,
    kind: &str,
    event: &str,
    description: &str,
) -> String {
    let namespace = super::command_namespace(kind);
    let command = format!("{namespace}.{event}");
    registry.buffer_command(&command, description, kind, event);
    super::register_scoped_command_alias(registry, kind, event, &command);
    command
}

pub(super) fn bind_event(
    registry: &mut dyn PluginRegistrar,
    kind: &str,
    event: &str,
    description: &str,
    keys: &[&str],
) {
    let command = register_buffer_command(registry, kind, event, description);
    for mode in ["normal", "select"] {
        registry.binding(kind, mode, keys, &command);
    }
}

pub(super) fn register_file_actions(
    registry: &mut dyn PluginRegistrar,
    kind: &str,
    open_description: &str,
    layer_description: &str,
) {
    super::file_actions::register(registry, kind);
    bind_event(registry, kind, "edit", open_description, &["g", "f"]);
    bind_event(registry, kind, "edit-layer", layer_description, &["e"]);
}

pub(super) fn register(registry: &mut dyn PluginRegistrar, kind: &str) {
    bind_event(registry, kind, "refresh", "Refresh browser", &["R"]);
    register_buffer_command(registry, kind, "preview", "Read preview");
    for (key, command) in [
        ("H", "preview.move-left"),
        ("J", "preview.move-down"),
        ("K", "preview.move-up"),
        ("L", "preview.move-right"),
    ] {
        for mode in ["normal", "select"] {
            registry.binding(kind, mode, &[key], command);
        }
    }
}
