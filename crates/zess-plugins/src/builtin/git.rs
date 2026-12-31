use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use zess_filter::{Case, Filter};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use zess_error::ErrorReport;
use zess_git::{
    Commit, CommitFile, CommitFileList, GitEntry, GitLineCountPhase, GitStatusRevision,
    GitWorktreeSnapshot, GitWorktreeUpdate, LineStats,
};
use zess_plugin::{
    BufferId, HostRequest, ItemSourceRevision, ModeId, OperationCompletion, OperationResult,
    PageDataSource, PathFilter, PluginHost, PluginInput, PluginOutput, QueryWatch,
    SnapshotPresentation, ViewId,
};
use zess_services::{QueryRequest, QueryResult};
use zess_ui::{ColumnAlignment, Display, DisplayRow};

use super::{
    Event, Services, ViewOptions,
    browser::{self, Browser, Task},
    file_actions::{Source, Yanks},
};
use zess_plugin::BufferPlugin;

mod commit_files;
mod history;
mod log;
mod mutation;
mod sidebar;
mod snapshot;
mod tree;

use history::HistoryPreview;
use mutation::{MutationIntent, MutationState, RunningMutation, finish_mutation_update};
use snapshot::{PendingSnapshot, SnapshotUpdate, SourceEdit};

use tree::{GitTree, ItemPath, LineCountState, TreeFiles};

#[cfg(test)]
mod mutation_tests;
#[cfg(test)]
mod scheduling_tests;
#[cfg(test)]
mod staging_tests;

pub(super) use commit_files::GitCommitFiles;
pub(super) use log::GitHistory;
pub(super) use sidebar::GitSidebar;
use sidebar::{SidebarModel, SidebarView};

pub(super) struct GitOptions {
    column_alignment: ColumnAlignment,
}

impl GitOptions {
    fn parse(options: &Value) -> Result<Self> {
        let column_alignment = match options.get("stats-alignment") {
            None => ColumnAlignment::All,
            Some(value) => match value.as_str() {
                Some("none") => ColumnAlignment::None,
                Some("consecutive") => ColumnAlignment::Consecutive,
                Some("all") => ColumnAlignment::All,
                _ => bail!("stats-alignment must be \"none\", \"consecutive\", or \"all\""),
            },
        };
        Ok(Self { column_alignment })
    }
}

pub(super) struct Gutter;

impl BufferPlugin for Gutter {
    fn update(&mut self, input: &PluginInput, _host: &mut dyn PluginHost) -> Result<PluginOutput> {
        let event = Event::parse(&input.event);
        let watches = if event == Event::ViewLeaving {
            Vec::new()
        } else {
            vec![QueryWatch::GitStatus]
        };
        let mut output = PluginOutput {
            watches: Some(watches),
            ..PluginOutput::default()
        };
        if browser::changed(event, input, |watch| *watch == QueryWatch::GitStatus) {
            output.requests.push(HostRequest::RefreshGitGutter);
        }
        Ok(output)
    }
}

#[derive(Default)]
enum ChangeTotals {
    #[default]
    Unknown,
    Ready(Counts),
    Failed(anyhow::Error),
    Unavailable,
}

struct Counts {
    additions: u64,
    deletions: u64,
    unknown_files: usize,
}

impl ChangeTotals {
    fn from_files<'a>(files: impl Iterator<Item = (&'a str, Option<LineStats>)>) -> Self {
        let mut paths = BTreeSet::new();
        let mut additions = 0;
        let mut deletions = 0;
        let mut unknown_files = 0;
        for (path, stats) in files {
            if !paths.insert(path) {
                continue;
            }
            if let Some(stats) = stats {
                additions += stats.additions;
                deletions += stats.deletions;
            } else {
                unknown_files += 1;
            }
        }
        Self::Ready(Counts {
            additions,
            deletions,
            unknown_files,
        })
    }

    fn from_commit_files(files: &[CommitFile]) -> Self {
        Self::from_files(
            files
                .iter()
                .map(|file| (file.path.as_str(), file.line_stats())),
        )
    }

    fn status(&self, loading: bool) -> serde_json::Value {
        match self {
            Self::Unknown if loading => json!({"git": {"state": "loading"}}),
            Self::Unknown => Value::Null,
            Self::Ready(Counts {
                additions,
                deletions,
                unknown_files,
            }) => json!({"git": {
                "state": if loading { "refreshing" } else { "ready" },
                "additions": additions,
                "deletions": deletions,
                "unknown_files": unknown_files,
            }}),
            Self::Failed(_) | Self::Unavailable => json!({"git": {"state": "failed"}}),
        }
    }
}

#[derive(Default)]
enum LoadResult {
    #[default]
    Unloaded,
    Partial,
    Ready,
    Failed(anyhow::Error),
}

fn complete_operation(
    operation_id: Option<String>,
    result: OperationResult,
    output: &mut PluginOutput,
) {
    if let Some(operation_id) = operation_id {
        output.completed_operations.push(OperationCompletion {
            operation_id,
            result,
        });
    }
}

fn operation_failed(
    operation_id: Option<String>,
    error: zess_error::ErrorReport,
    output: &mut PluginOutput,
) {
    complete_operation(
        operation_id,
        OperationResult::Failed {
            error: error.clone(),
        },
        output,
    );
    output.requests.push(HostRequest::Error { error });
}

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
struct LoadGeneration(u64);

#[derive(Default)]
struct GitList {
    result: LoadResult,
    revision: u64,
    load_generation: LoadGeneration,
    published_generation: LoadGeneration,
    totals: ChangeTotals,
}

impl GitList {
    fn load_failed(&mut self, generation: LoadGeneration, error: anyhow::Error) {
        self.published_generation = generation;
        self.result = LoadResult::Failed(error);
        self.totals = ChangeTotals::Unavailable;
        self.revision += 1;
    }
}

pub(super) struct GitView<V: ViewState> {
    options: ViewOptions<GitOptions>,
    filter: PathFilter,
    load: Option<GitLoad<V::Progress>>,
    yanks: Yanks,
    state: V,
}

impl<V: ViewState> Default for GitView<V> {
    fn default() -> Self {
        Self {
            options: ViewOptions::default(),
            filter: PathFilter::default(),
            load: None,
            yanks: Yanks::default(),
            state: V::default(),
        }
    }
}

pub(super) trait ViewState: Default {
    type Progress;

    fn cloned(&self) -> Self;

    fn leave(&mut self) -> Option<OperationCompletion>;
}

impl<V: ViewState> GitView<V> {
    fn cancel_operations(&mut self) -> impl Iterator<Item = OperationCompletion> {
        self.yanks.cancel().chain(self.state.leave())
    }

    fn leave(&mut self, completions: &mut Vec<OperationCompletion>) {
        completions.extend(self.cancel_operations());
        self.load = None;
    }
}

struct Views<V: ViewState> {
    active: BTreeMap<(BufferId, ViewId), GitView<V>>,
    completions: Vec<OperationCompletion>,
}

impl<V: ViewState> Views<V> {
    const fn new() -> Self {
        Self {
            active: BTreeMap::new(),
            completions: Vec::new(),
        }
    }

    fn enter(
        &mut self,
        event: Event,
        input: &PluginInput,
    ) -> (&mut GitView<V>, &mut Vec<OperationCompletion>) {
        let key = (input.buffer_id, input.view_id);
        if event == Event::ViewCloned
            && let Some(source) = input.argument["source_view"].as_u64()
            && let Some(old) = self.active.get(&(input.buffer_id, source))
        {
            self.active.insert(
                key,
                GitView {
                    filter: old.filter.clone(),
                    state: old.state.cloned(),
                    ..GitView::default()
                },
            );
        }
        (self.active.entry(key).or_default(), &mut self.completions)
    }

    fn poll(&mut self, services: &Services) -> Vec<PluginOutput> {
        let mut outputs = Vec::new();
        outputs.extend(self.completions.drain(..).map(|completion| PluginOutput {
            completed_operations: vec![completion],
            ..PluginOutput::default()
        }));
        for view in self.active.values_mut() {
            outputs.extend(view.yanks.poll(services));
        }
        outputs
    }

    fn remove_buffer_view(&mut self, buffer: BufferId, view: ViewId) {
        if let Some(mut view) = self.active.remove(&(buffer, view)) {
            self.completions.extend(view.cancel_operations());
        }
    }

    fn remove_matching(&mut self, matches: impl Fn(BufferId, ViewId) -> bool) {
        self.active.retain(|&(buffer, id), view| {
            if matches(buffer, id) {
                self.completions.extend(view.cancel_operations());
                return false;
            }
            true
        });
    }
}

struct GitLoad<P> {
    task: Task,
    progress: P,
    generation: LoadGeneration,
    published_revision: u64,
}

impl<P> GitLoad<P> {
    fn start(
        services: &Services,
        request: &QueryRequest,
        model: &GitList,
        progress: P,
    ) -> Result<Self> {
        Ok(Self {
            task: Task::start(services, request.clone())?,
            progress,
            generation: model.load_generation,
            published_revision: model.revision,
        })
    }

    fn is_stale(&self, model: &GitList) -> bool {
        self.generation < model.published_generation
            || (self.generation == model.published_generation
                && self.published_revision != model.revision)
    }
}

impl<V: ViewState> GitView<V> {
    fn should_reload(
        &self,
        request: &QueryRequest,
        event: Event,
        input: &PluginInput,
        model: &GitList,
        output: &mut PluginOutput,
    ) -> bool {
        let watch = request
            .watch()
            .expect("the Git page load has an observable source");

        if event == Event::ViewLeaving {
            output.watches = Some(Vec::new());
            return false;
        }
        let refresh = matches!(
            event,
            Event::Refresh | Event::Init | Event::ViewEntered | Event::ViewCloned
        ) || (self.load.is_none()
            && (browser::changed(event, input, |changed| changed == &watch)
                || matches!(model.result, LoadResult::Unloaded)));
        output.watches = Some(vec![watch]);
        refresh
    }

    fn start_load(
        &mut self,
        model: &mut GitList,
        services: &Services,
        request: &QueryRequest,
        progress: V::Progress,
        output: &mut PluginOutput,
    ) {
        model.load_generation.0 += 1;
        match GitLoad::start(services, request, model, progress) {
            Ok(load) => self.load = Some(load),
            Err(error) => {
                self.load = None;
                model.load_failed(model.load_generation, error.context(request.operation()));
                output.changed = true;
            }
        }
    }

    fn display(
        &self,
        model: &GitList,
        input: &PluginInput,
        mut display: Display,
        path_warning: Option<&str>,
        received_files: bool,
    ) -> Display {
        let header = &mut display.header;
        if !self.filter.is_empty() && input.mode != ModeId::FILTER {
            header.push_str("  /");
            header.push_str(self.filter.source());
        }
        let error = match (&model.result, &model.totals) {
            (LoadResult::Failed(error), _) | (_, ChangeTotals::Failed(error)) => {
                Some(format!("{error:#}"))
            }
            _ => None,
        };
        for diagnostic in [error.as_deref(), path_warning].into_iter().flatten() {
            if !header.is_empty() {
                header.push_str("  ");
            }
            header.push_str(diagnostic);
        }

        display.loading |= self.load.is_some();
        let mut status = model.totals.status(display.loading && !received_files);
        if let Some(error) = error {
            status["error"] = error.into();
        }

        display.status = status;
        display.title = "Git".into();
        display
    }

    fn finish(&mut self, services: &Services, event: Event, output: &mut PluginOutput) {
        self.yanks.advance(services, event, output);
        let display = output.display.as_mut().unwrap();
        if let Some(load) = &self.load {
            display.status["git"]["query_id"] = load.generation.0.into();
            output.requests.push(HostRequest::Schedule { after_ms: 50 });
        }
    }
}

impl<V: ViewState<Progress = ()>> GitView<V> {
    fn load_list(
        &mut self,
        model: &mut GitList,
        services: &Services,
        request: &QueryRequest,
        input: &PluginInput,
        output: &mut PluginOutput,
    ) -> Result<Option<QueryResult>> {
        let event = Event::parse(&input.event);
        if event == Event::FilterChanged {
            let query = input.query.as_ref().context("Filter query is required")?;
            self.filter = PathFilter::unscoped(Filter::compile(query, Case::Sensitive)?);
        }
        if self.load.as_ref().is_some_and(|load| load.is_stale(model)) {
            self.load = None;
        }
        if self.should_reload(request, event, input, model, output) {
            self.start_load(model, services, request, (), output);
        }
        let Some(load) = &mut self.load else {
            return Ok(None);
        };
        let result = match load.task.poll() {
            Ok(None) => return Ok(None),
            Ok(Some(result)) => {
                model.published_generation = load.generation;
                model.result = LoadResult::Ready;
                model.revision += 1;
                Some(result)
            }
            Err(error) => {
                model.load_failed(load.generation, error.context(request.operation()));
                None
            }
        };
        self.load = None;
        output.changed = true;
        Ok(result)
    }
}

pub(super) trait ListModel: Default {
    type View: ViewState<Progress = ()>;

    fn update(
        &mut self,
        view: &mut GitView<Self::View>,
        services: &Services,
        options: &GitOptions,
        event: Event,
        input: &PluginInput,
        completions: &mut Vec<OperationCompletion>,
    ) -> Result<PluginOutput>;
}

pub(super) struct GitListPage<M: ListModel> {
    services: Services,
    models: BTreeMap<BufferId, M>,
    views: Views<M::View>,
}

impl<M: ListModel> GitListPage<M> {
    pub(super) const fn new(services: Services) -> Self {
        Self {
            services,
            models: BTreeMap::new(),
            views: Views::new(),
        }
    }
}

impl<M: ListModel> BufferPlugin for GitListPage<M> {
    fn rebuilds_page_projection(&self) -> bool {
        true
    }

    fn validate_view_options(&self, options: &Value) -> Result<()> {
        GitOptions::parse(options).map(|_| ())
    }

    fn poll_operations(&mut self) -> Vec<PluginOutput> {
        self.views.poll(&self.services)
    }

    fn remove_buffer_view(&mut self, buffer: BufferId, view: ViewId) {
        self.views.remove_buffer_view(buffer, view);
    }

    fn remove_view(&mut self, id: ViewId) {
        self.views.remove_matching(|_, view| view == id);
    }

    fn remove_buffer(&mut self, id: BufferId) {
        self.models.remove(&id);
        self.views.remove_matching(|buffer, _| buffer == id);
    }

    fn update(&mut self, input: &PluginInput, _host: &mut dyn PluginHost) -> Result<PluginOutput> {
        let event = Event::parse(&input.event);
        let (view, completions) = self.views.enter(event, input);
        let options = view.options.resolve(&input.options, GitOptions::parse)?;
        let model = self.models.entry(input.buffer_id).or_default();
        if event == Event::ViewLeaving {
            view.leave(completions);
        }
        let mut output = model.update(view, &self.services, &options, event, input, completions)?;
        view.finish(&self.services, event, &mut output);
        Ok(output)
    }
}

const fn cancelled_operation(operation_id: String) -> OperationCompletion {
    OperationCompletion {
        operation_id,
        result: OperationResult::Cancelled,
    }
}

fn command_primary<'a>(
    event: Event,
    input: &'a PluginInput,
    output: &mut PluginOutput,
    available: impl FnOnce(&str) -> bool,
) -> Option<&'a str> {
    let command_primary = input.selection.primary.as_deref();
    if matches!(
        event,
        Event::Open
            | Event::Preview
            | Event::Edit
            | Event::EditLayer
            | Event::ShowCommitDiff
            | Event::YankCommit
    ) && let Some(id) = command_primary
        && !available(id)
    {
        operation_failed(
            input.context.operation_id.clone(),
            zess_error::ErrorReport::message(format!("Selected item is unavailable: {id}")),
            output,
        );
        return None;
    }
    command_primary
}

fn preview_target<'a>(
    event: Event,
    view_primary: Option<&'a str>,
    command_primary: Option<&'a str>,
) -> (Option<&'a str>, Event) {
    let primary = match event {
        Event::Open | Event::Preview | Event::ShowCommitDiff => command_primary.or(view_primary),
        _ => view_primary,
    };
    let preview_event = match event {
        Event::Open | Event::Preview | Event::ShowCommitDiff if command_primary.is_none() => {
            Event::Unknown
        }
        _ => event,
    };
    (primary, preview_event)
}
