use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use zess_filter::{Case, Filter};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use zess_error::ErrorReport;
use zess_git::{
    Commit, CommitFile, CommitFileList, GitEntry, GitLineCountPhase, GitStatusRevision,
    GitWorktreeSnapshot, GitWorktreeUpdate, LineStats, PagerCommand,
};
use zess_plugin::{
    BufferId, GitFilePage, HostRequest, ItemFilterDomain, ItemSourceRevision, ModeId, Navigation,
    OperationCompletion, OperationResult, PageCachePolicy, PageNavigationSource, PathFilter,
    PluginInput, PluginOutput, QueryWatch, SnapshotPresentation, ViewId,
};
use zess_services::{QueryRequest, QueryResult};
use zess_ui::{ColumnAlignment, Display, DisplayRow};

use super::{
    Event, Services, ViewOptions,
    browser::{self, Browser, Task},
    file_actions::{Source, Target, TargetKind, Yanks},
};
use zess_plugin::BufferPlugin;

mod history;
mod mutation;
mod preview;
mod snapshot;
mod tree;

use history::HistoryPreview;
use mutation::{MutationIntent, MutationState, RunningMutation, finish_mutation_update};
use preview::PreviewUpdate;
use snapshot::{PendingSnapshot, SnapshotUpdate, SourceEdit};

use tree::{GitTree, ItemPath, LineCountState, TreeFiles, ViewMode};

#[cfg(test)]
mod mutation_tests;
#[cfg(test)]
mod scheduling_tests;
#[cfg(test)]
mod staging_tests;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Page {
    Changes,
    Sidebar,
    History,
    CommitFiles,
}

impl Page {
    pub(super) const fn kind(self) -> &'static str {
        match self {
            Self::Changes => "git",
            Self::Sidebar => "git-sidebar",
            Self::History => "git-history",
            Self::CommitFiles => "git-commit-files",
        }
    }

    const fn tab(self) -> Self {
        match self {
            Self::Changes | Self::Sidebar => Self::Changes,
            Self::History | Self::CommitFiles => Self::History,
        }
    }

    const fn tab_name(self) -> &'static str {
        match self.tab() {
            Self::Changes => "changes",
            _ => "history",
        }
    }

    pub(super) const fn tab_action(self) -> &'static str {
        match self.tab() {
            Self::Changes => "page-changes",
            _ => "page-history",
        }
    }

    pub(super) fn tab_command(self, target: Self) -> String {
        format!(
            "{}.{}",
            super::command_namespace(self.kind()),
            target.tab_action()
        )
    }

    pub(super) fn other_tab(self) -> Self {
        if self == Self::Changes {
            Self::History
        } else {
            Self::Changes
        }
    }

    pub(super) fn tab_request(self, target: Self) -> HostRequest {
        HostRequest::Navigate {
            navigation: Navigation::Page {
                group: "git".into(),
                current: self.tab_name().into(),
                page: target.tab_name().into(),
                kind: target.kind().into(),
                argument: json!({}),
                source: Some(PageNavigationSource {
                    kind: self.kind().into(),
                    tab_kind: self.tab().kind().into(),
                }),
            },
        }
    }

    const fn publishes_worktree(self) -> bool {
        matches!(self, Self::Changes | Self::Sidebar)
    }

    fn reconcile_selection(self, event: Event, input: &PluginInput, output: &mut PluginOutput) {
        let rows = &output.display.as_ref().unwrap().rows;
        let selection = if self == Self::Sidebar {
            output
                .selection
                .as_ref()
                .unwrap_or_else(|| input.view_selection())
        } else {
            input.view_selection()
        };
        let first_file = if self != Self::History
            && selection
                .primary
                .as_ref()
                .is_none_or(|id| !rows.iter().any(|row| &row.id == id))
        {
            rows.iter()
                .find(|row| matches!(ItemPath::parse(&row.id), Some(ItemPath::File(_))))
                .map(|row| row.id.clone())
        } else {
            None
        };
        if self == Self::History && event == Event::FilterChanged {
            output.selection = Some(browser::single(rows.first().map(|row| row.id.clone())));
        } else if let Some(id) = first_file {
            output.selection = Some(browser::single(Some(id)));
        }
        browser::reconcile(input, output);
    }
}

struct GitOptions {
    diff_pager: Option<PagerCommand>,
    diff_file_header: bool,
    tree_mode: ViewMode,
    column_alignment: ColumnAlignment,
}

impl GitOptions {
    fn parse(page: Page, options: &Value) -> Result<Self> {
        let diff_pager = options
            .get("diff-pager")
            .map(|value| {
                let pager: PagerCommand = serde_json::from_value(value.clone())
                    .context("diff-pager must be an object with a program string and an args array of strings")?;
                anyhow::ensure!(
                    !pager.program.trim().is_empty(),
                    "diff-pager program must not be empty"
                );
                anyhow::ensure!(
                    !pager.program.contains('\0')
                        && pager.args.iter().all(|arg| !arg.contains('\0')),
                    "diff-pager program and arguments must not contain NUL"
                );
                Ok(pager)
            })
            .transpose()?;
        let diff_file_header = options
            .get("diff-file-header")
            .map(|value| {
                value
                    .as_bool()
                    .context("diff-file-header must be a boolean")
            })
            .transpose()?
            .unwrap_or(false);
        let tree_mode = if page == Page::History {
            ViewMode::Tree
        } else {
            tree::parse_view_mode(page, options)?
        };
        let column_alignment = match options.get("stats-alignment") {
            None => ColumnAlignment::All,
            Some(value) => match value.as_str() {
                Some("none") => ColumnAlignment::None,
                Some("consecutive") => ColumnAlignment::Consecutive,
                Some("all") => ColumnAlignment::All,
                _ => bail!("stats-alignment must be \"none\", \"consecutive\", or \"all\""),
            },
        };
        Ok(Self {
            diff_pager,
            diff_file_header,
            tree_mode,
            column_alignment,
        })
    }
}

pub(super) struct Gutter;

impl BufferPlugin for Gutter {
    fn update(&mut self, input: &PluginInput) -> Result<PluginOutput> {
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

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum CommitLineCountError {
    Report(ErrorReport),
    Message(String),
}

#[derive(serde::Deserialize)]
struct CommitFilesArgument {
    files: Vec<CommitFile>,
    path_warning: Option<String>,
    line_count_error: Option<CommitLineCountError>,
}

impl From<CommitFilesArgument> for CommitFileList {
    fn from(argument: CommitFilesArgument) -> Self {
        Self {
            files: argument.files,
            path_warning: argument.path_warning,
            line_count_error: argument.line_count_error.map(|error| match error {
                CommitLineCountError::Report(report) => report.into(),
                CommitLineCountError::Message(message) => anyhow::Error::msg(message),
            }),
        }
    }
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
struct Model {
    worktree: Option<Arc<GitWorktreeSnapshot>>,
    commits: Vec<Commit>,
    files: Vec<CommitFile>,
    commit: String,
    path_warning: Option<String>,
    result: LoadResult,
    revision: u64,
    worktree_items_revision: u64,
    load_generation: LoadGeneration,
    published_generation: LoadGeneration,
    totals: ChangeTotals,
    mutation: MutationState,
}

impl Model {
    fn entries(&self) -> &[GitEntry] {
        self.worktree
            .as_ref()
            .map_or(&[], |snapshot| snapshot.entries.as_slice())
    }

    fn item_source_revision(&self) -> Option<ItemSourceRevision> {
        self.worktree
            .as_ref()
            .map(|snapshot| ItemSourceRevision(snapshot.scan.get()))
    }

    fn adopt_worktree(&mut self, services: &Services) -> bool {
        let services = services.borrow();
        let Some(snapshot) = services.git_worktree() else {
            return false;
        };
        if self
            .worktree
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, snapshot))
        {
            return false;
        }
        self.result = match snapshot.line_counts {
            GitLineCountPhase::Pending => LoadResult::Partial,
            GitLineCountPhase::Complete | GitLineCountPhase::Failed => LoadResult::Ready,
        };
        self.totals = match snapshot.line_counts {
            GitLineCountPhase::Complete => ChangeTotals::from_files(
                snapshot
                    .entries
                    .iter()
                    .map(|entry| (entry.path.as_str(), entry.line_stats)),
            ),
            GitLineCountPhase::Pending | GitLineCountPhase::Failed => ChangeTotals::Unavailable,
        };
        if self
            .worktree
            .as_ref()
            .is_none_or(|current| !current.same_ordered_items(snapshot))
        {
            self.worktree_items_revision += 1;
        }
        self.worktree = Some(snapshot.clone());
        self.revision += 1;
        true
    }

    fn publish_commit_files(&mut self, list: CommitFileList) {
        self.totals = match list.line_count_error {
            Some(error) => ChangeTotals::Failed(error.context("git.commit-files")),
            None => ChangeTotals::from_commit_files(&list.files),
        };
        self.files = list.files;
        self.path_warning = list.path_warning;
    }

    fn load_request(
        &mut self,
        page: Page,
        event: Event,
        input: &PluginInput,
    ) -> Result<(QueryRequest, bool)> {
        let mut received_files = false;
        let request = match page {
            Page::Changes | Page::Sidebar => QueryRequest::Status {},
            Page::History => QueryRequest::Log {},
            Page::CommitFiles => {
                if let Some(commit) = input.argument["commit"].as_str() {
                    self.commit = commit.into();
                    if matches!(event, Event::Init | Event::ViewEntered)
                        && input
                            .argument
                            .get("files")
                            .is_some_and(|files| !files.is_null())
                    {
                        let argument = CommitFilesArgument::deserialize(&input.argument)?;
                        self.publish_commit_files(argument.into());
                        received_files = true;
                        self.result = LoadResult::Ready;
                        self.revision += 1;
                    }
                }
                QueryRequest::CommitFiles {
                    commit: self.commit.clone(),
                }
            }
        };
        Ok((request, received_files))
    }

    fn load_failed(&mut self, generation: LoadGeneration, error: anyhow::Error) {
        self.published_generation = generation;
        self.result = LoadResult::Failed(error);
        self.totals = ChangeTotals::Unavailable;
        self.mutation.status_settled();
        self.revision += 1;
    }
}

#[derive(Default)]
struct GitView {
    published_worktree: Option<Arc<GitWorktreeSnapshot>>,
    options: ViewOptions<GitOptions>,
    filter: PathFilter,
    tree: GitTree,
    load: Option<GitLoad>,
    browser: Browser,
    diffs: [Browser; 2],
    history: HistoryPreview,
    snapshot: Option<PendingSnapshot>,
    yanks: Yanks,
    mutation: MutationIntent,
    diff_refresh: DiffRefresh,
}

impl GitView {
    fn cancel_operations(&mut self) -> Vec<OperationCompletion> {
        let mut completions = self.yanks.cancel();
        completions.extend(std::mem::take(&mut self.mutation).cancel());
        completions.extend(PendingSnapshot::cancel(&mut self.snapshot));
        completions
    }

    fn start_load(
        &mut self,
        model: &mut Model,
        services: &Services,
        request: &QueryRequest,
        comparison_paths: Option<BTreeSet<String>>,
        output: &mut PluginOutput,
    ) {
        model.load_generation.0 += 1;
        match GitLoad::start(services, request, model, comparison_paths) {
            Ok(load) => self.load = Some(load),
            Err(error) => {
                self.load = None;
                model.load_failed(model.load_generation, error.context(request.operation()));
                output.changed = true;
            }
        }
    }

    fn poll_load(
        &mut self,
        model: &mut Model,
        page: Page,
        services: &Services,
        request: &QueryRequest,
        output: &mut PluginOutput,
    ) -> Result<Option<HostRequest>> {
        let mut comparison_refresh = None;
        if let Some(load) = &mut self.load {
            let result = load.task.poll();
            match result {
                Ok(Some(result)) => {
                    match (page, result) {
                        (
                            Page::Changes | Page::Sidebar,
                            QueryResult::Status {
                                snapshot,
                                line_count_error,
                            },
                        ) => {
                            model.adopt_worktree(services);
                            if model
                                .worktree
                                .as_ref()
                                .is_some_and(|current| current.scan == snapshot.scan)
                            {
                                if let Some(error) = line_count_error {
                                    model.totals =
                                        ChangeTotals::Failed(error.context(request.operation()));
                                }
                                if page == Page::Sidebar {
                                    comparison_refresh =
                                        load.comparison_refresh(snapshot.scan, &model.mutation);
                                }
                            }
                        }
                        (Page::History, QueryResult::Log { commits }) => {
                            model.commits = commits;
                            model.totals = ChangeTotals::default();
                        }
                        (Page::CommitFiles, QueryResult::CommitFiles(list)) => {
                            model.publish_commit_files(list);
                        }
                        _ => bail!("Git query returned another kind of result"),
                    }
                    model.published_generation = load.generation;
                    self.load = None;
                    if !page.publishes_worktree() {
                        model.result = LoadResult::Ready;
                    }
                    model.mutation.status_settled();
                    model.revision += 1;
                    output.changed = true;
                }
                Ok(None) => {
                    if page.publishes_worktree()
                        && let Some(progress) = load.task.status_progress()?
                    {
                        model.adopt_worktree(services);
                        if page == Page::Sidebar
                            && model
                                .worktree
                                .as_ref()
                                .is_some_and(|current| current.scan == progress.scan)
                        {
                            comparison_refresh =
                                load.comparison_refresh(progress.scan, &model.mutation);
                        }
                        model.published_generation = load.generation;
                        load.published_revision = model.revision;
                        output.changed = true;
                    }
                }
                Err(error) => {
                    let generation = load.generation;
                    self.load = None;
                    model.load_failed(generation, error.context(request.operation()));
                    output.changed = true;
                }
            }
        }
        Ok(comparison_refresh)
    }

    fn project_items(
        &mut self,
        model: &Model,
        page: Page,
        tree_mode: ViewMode,
        event: Event,
        input: &PluginInput,
        output: &mut PluginOutput,
    ) -> Vec<DisplayRow> {
        if page == Page::History {
            model
                .commits
                .iter()
                .filter_map(|commit| {
                    let text = format!(
                        "{} {}",
                        &commit.oid[..8.min(commit.oid.len())],
                        commit.message.lines().next().unwrap_or("")
                    );
                    self.filter.is_match(&text).then(|| DisplayRow {
                        id: commit.oid.clone(),
                        matches: self.filter.match_ranges(&text),
                        text,
                        ..DisplayRow::default()
                    })
                })
                .collect()
        } else {
            let (files, items_revision) = match page {
                Page::Changes => (
                    TreeFiles::Changes(model.entries()),
                    model.worktree_items_revision,
                ),
                Page::Sidebar => (
                    TreeFiles::Sidebar(model.entries()),
                    model.worktree_items_revision,
                ),
                Page::CommitFiles => (TreeFiles::Commit(&model.files), model.revision),
                Page::History => unreachable!(),
            };
            self.tree.update(
                files,
                tree_mode,
                items_revision,
                &self.filter,
                match (&model.result, &model.totals) {
                    (_, ChangeTotals::Failed(_)) | (LoadResult::Failed(_), _) => {
                        LineCountState::Failed
                    }
                    _ if model.worktree.as_ref().is_some_and(|snapshot| {
                        snapshot.line_counts == GitLineCountPhase::Failed
                    }) =>
                    {
                        LineCountState::Failed
                    }
                    (LoadResult::Ready, _) => LineCountState::Ready,
                    (LoadResult::Partial | LoadResult::Unloaded, _) => LineCountState::Loading,
                },
            );
            let primary = input.view_selection().primary.as_deref();
            if page == Page::Sidebar
                && let Some(primary) = primary
            {
                if event == Event::Select {
                    self.tree.reveal(primary);
                }
                if event != Event::FilterChanged
                    && self.tree.item_path(primary).is_none()
                    && let Some(ItemPath::File(path)) = ItemPath::parse(primary)
                    && let Some(id) = self.tree.sidebar_file_near(path)
                {
                    self.tree.reveal(&id);
                    output.selection = Some(browser::single(Some(id)));
                }
            }
            if output.selection.is_none() {
                output.selection =
                    tree::navigate(&mut self.tree, event, input.selection.primary.as_deref());
            }
            self.tree.rows()
        }
    }

    fn display(
        &self,
        model: &Model,
        page: Page,
        options: &GitOptions,
        input: &PluginInput,
        rows: Vec<DisplayRow>,
        received_files: bool,
    ) -> Display {
        let mut header = match page {
            Page::Changes | Page::Sidebar | Page::History => String::new(),
            Page::CommitFiles => format!("Commit › {}", &model.commit[..8.min(model.commit.len())]),
        };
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
        let path_warning = model
            .worktree
            .as_ref()
            .and_then(|snapshot| snapshot.path_warning.as_ref())
            .or(model.path_warning.as_ref());
        for diagnostic in [error.as_ref(), path_warning].into_iter().flatten() {
            if header.is_empty() {
                header = diagnostic.clone();
            } else {
                header.push_str("  ");
                header.push_str(diagnostic);
            }
        }
        let loading = self.load.is_some()
            || model
                .worktree
                .as_ref()
                .is_some_and(|snapshot| snapshot.line_counts == GitLineCountPhase::Pending);
        let mut status = model.totals.status(loading && !received_files);
        if let Some(error) = error {
            status["error"] = error.into();
        }
        Display {
            title: "Git".into(),
            tabs: if page == Page::Sidebar {
                Vec::new()
            } else {
                [("Changes", Page::Changes), ("History", Page::History)]
                    .into_iter()
                    .map(|(label, target)| zess_ui::DisplayTab {
                        label: label.into(),
                        command: page.tab_command(target),
                        active: page.tab() == target,
                    })
                    .collect()
            },
            header,
            rows,
            rows_revision: matches!(page, Page::Changes | Page::CommitFiles)
                .then_some(self.tree.rows_revision()),
            column_alignment: if page == Page::History {
                ColumnAlignment::All
            } else {
                options.column_alignment
            },
            right_inset: usize::from(matches!(page, Page::Changes | Page::CommitFiles)),
            status,
            loading,
            ..Display::default()
        }
    }

    fn publish_worktree(&mut self, model: &Model, services: &Services, output: &mut PluginOutput) {
        if let Some(snapshot) = &model.worktree {
            let previous = self.published_worktree.as_ref();
            if previous.is_none_or(|base| !Arc::ptr_eq(snapshot, base)) {
                output.git_worktree = Some(
                    previous
                        .and_then(|base| services.borrow().git_worktree_delta(snapshot, base))
                        .map_or_else(
                            || GitWorktreeUpdate::Snapshot((**snapshot).clone()),
                            GitWorktreeUpdate::Delta,
                        ),
                );
                self.published_worktree = Some(snapshot.clone());
                output.changed = true;
            }
        }
    }

    fn queue_yank(
        &mut self,
        model: &Model,
        page: Page,
        event: Event,
        input: &PluginInput,
        services: &Services,
        output: &mut PluginOutput,
    ) -> Result<()> {
        if !matches!(
            event,
            Event::YankPath
                | Event::YankAbsolutePath
                | Event::YankName
                | Event::YankContent
                | Event::YankDiff
        ) {
            return Ok(());
        }
        let targets = input
            .selection
            .selected
            .iter()
            .map(|id| {
                let item = self
                    .tree
                    .item_path(id)
                    .with_context(|| format!("Selected path is unavailable: {id}"))?;
                let (path, kind) = match item {
                    ItemPath::Directory(path) => (path, TargetKind::Directory),
                    ItemPath::File(path) => (
                        path,
                        TargetKind::File {
                            source: if page == Page::CommitFiles {
                                Source::Commit(model.commit.clone())
                            } else {
                                Source::Worktree
                            },
                            original_path: self.tree.original_path(id).map(str::to_owned),
                        },
                    ),
                };
                Ok(Target {
                    path: path.into(),
                    name: std::path::Path::new(path)
                        .file_name()
                        .context("Selected path has no file name")?
                        .to_string_lossy()
                        .into_owned(),
                    kind,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        self.yanks.queue(services, event, input, targets, output)?;
        Ok(())
    }
}

struct GitLoad {
    task: Task,
    epoch: u64,
    generation: LoadGeneration,
    published_revision: u64,
    comparison_paths: Option<BTreeSet<String>>,
    comparison_scan: Option<GitStatusRevision>,
}

impl GitLoad {
    fn start(
        services: &Services,
        request: &QueryRequest,
        model: &Model,
        comparison_paths: Option<BTreeSet<String>>,
    ) -> Result<Self> {
        Ok(Self {
            task: Task::start(services, request.clone())?,
            epoch: model.mutation.epoch(),
            generation: model.load_generation,
            published_revision: model.revision,
            comparison_paths,
            comparison_scan: None,
        })
    }

    fn is_stale(&self, model: &Model) -> bool {
        self.epoch != model.mutation.epoch()
            || self.generation < model.published_generation
            || (self.generation == model.published_generation
                && self.published_revision != model.revision)
    }

    fn comparison_refresh(
        &mut self,
        scan: GitStatusRevision,
        mutation: &MutationState,
    ) -> Option<HostRequest> {
        if self.comparison_scan.replace(scan) == Some(scan) {
            return None;
        }
        let mut paths = self.comparison_paths.clone();
        if let MutationState::RefreshingStatus {
            paths: Some(mutation_paths),
            ..
        } = mutation
        {
            paths
                .get_or_insert_default()
                .extend(mutation_paths.iter().cloned());
        }
        Some(HostRequest::RefreshGitComparisons {
            paths: paths.map(|paths| paths.into_iter().collect()),
        })
    }
}

enum DiffRefresh {
    Current { epoch: u64 },
    WaitingForStatus { epoch: u64, focus: Option<String> },
    LoadingDiffs { epoch: u64, focus: Option<String> },
}

impl Default for DiffRefresh {
    fn default() -> Self {
        Self::Current { epoch: 0 }
    }
}

impl DiffRefresh {
    const fn epoch(&self) -> u64 {
        match self {
            Self::Current { epoch }
            | Self::WaitingForStatus { epoch, .. }
            | Self::LoadingDiffs { epoch, .. } => *epoch,
        }
    }
}

const fn cancelled_operation(operation_id: String) -> OperationCompletion {
    OperationCompletion {
        operation_id,
        result: OperationResult::Cancelled,
    }
}

fn finish_output(model: &Model, view: &GitView, output: &mut PluginOutput) {
    let display = output.display.as_mut().unwrap();
    if let Some(load) = &view.load {
        display.status["git"]["query_id"] = load.generation.0.into();
    }
    if let MutationState::Writing { epoch, mutation } = &model.mutation {
        display.loading = true;
        display.status["git"]["write_epoch"] = (*epoch).into();
        if let Some(command) = mutation.task.command() {
            display.status["git"]["write_command"] = command.into();
        }
    }
    if view.load.is_some()
        || matches!(model.mutation, MutationState::Writing { .. })
        || model
            .worktree
            .as_ref()
            .is_some_and(|snapshot| snapshot.line_counts == GitLineCountPhase::Pending)
    {
        output.requests.push(HostRequest::Schedule { after_ms: 50 });
    }
}

pub(super) struct Git {
    services: Services,
    page: Page,
    models: BTreeMap<BufferId, Model>,
    views: BTreeMap<(BufferId, ViewId), GitView>,
    detached_mutations: Vec<RunningMutation>,
    completed_mutations: Vec<PluginOutput>,
    operation_completions: Vec<OperationCompletion>,
}

impl Git {
    pub(super) const fn new(services: Services, page: Page) -> Self {
        Self {
            services,
            page,
            models: BTreeMap::new(),
            views: BTreeMap::new(),
            detached_mutations: Vec::new(),
            completed_mutations: Vec::new(),
            operation_completions: Vec::new(),
        }
    }
}

impl Git {
    pub(super) fn poll_operations(&mut self) -> Vec<PluginOutput> {
        let mut outputs = std::mem::take(&mut self.completed_mutations);
        outputs.extend(
            self.models
                .values_mut()
                .filter_map(|model| model.mutation.poll(&self.services)),
        );
        self.detached_mutations.retain_mut(|mutation| {
            if let Some((output, _)) = mutation.poll(&self.services) {
                outputs.push(output);
                false
            } else {
                true
            }
        });
        outputs.extend(
            self.operation_completions
                .drain(..)
                .map(|completion| PluginOutput {
                    completed_operations: vec![completion],
                    ..PluginOutput::default()
                }),
        );
        for view in self.views.values_mut() {
            outputs.extend(view.yanks.poll(&self.services));
        }
        outputs
    }
}

impl BufferPlugin for Git {
    fn page_cache_policy(&self) -> PageCachePolicy {
        match self.page {
            Page::Changes => PageCachePolicy::GitFiles(GitFilePage::Changes),
            Page::Sidebar => PageCachePolicy::GitFiles(GitFilePage::Sidebar),
            Page::History | Page::CommitFiles => PageCachePolicy::Rows,
        }
    }

    fn item_filter_domain(&self) -> ItemFilterDomain {
        match self.page {
            Page::Changes | Page::Sidebar => ItemFilterDomain::WorkspacePath,
            Page::History | Page::CommitFiles => ItemFilterDomain::Text,
        }
    }

    fn rebuilds_page_projection(&self) -> bool {
        match self.page {
            Page::Changes | Page::History | Page::CommitFiles => true,
            Page::Sidebar => false,
        }
    }

    fn validate_view_options(&self, options: &Value) -> Result<()> {
        GitOptions::parse(self.page, options).map(|_| ())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "The update records completed writes and captures mutation targets before refreshing the model, then projects the current selection for display."
    )]
    fn update(&mut self, input: &PluginInput) -> Result<PluginOutput> {
        let event = Event::parse(&input.event);
        let sidebar = self.page == Page::Sidebar;
        let key = (input.buffer_id, input.view_id);
        if event == Event::ViewCloned
            && let Some(source) = input.argument["source_view"].as_u64()
            && let Some(old) = self.views.get(&(input.buffer_id, source))
        {
            self.views.insert(
                key,
                GitView {
                    filter: old.filter.clone(),
                    tree: old.tree.cloned(),
                    browser: Browser::cloned(),
                    diffs: [Browser::cloned(), Browser::cloned()],
                    ..GitView::default()
                },
            );
        }
        let view = self.views.entry(key).or_default();
        let options = view.options.resolve(&input.options, |options| {
            GitOptions::parse(self.page, options)
        })?;
        let mut tree_mode = options.tree_mode;
        let model = self.models.entry(input.buffer_id).or_default();
        let mut output = PluginOutput::default();
        let publishes_worktree = self.page.publishes_worktree();
        if let Some(completion) = model.mutation.poll(&self.services) {
            // View requests can fail independently of the completed write.
            self.completed_mutations.push(completion);
            output.changed = true;
        }
        let mut comparison_refresh = None;
        if publishes_worktree {
            output.changed |= model.adopt_worktree(&self.services);
            if let MutationState::RefreshingStatus {
                checkpoint: Some(_),
                paths,
                ..
            } = &model.mutation
            {
                if sidebar && paths.is_none() {
                    comparison_refresh = Some(HostRequest::RefreshGitComparisons { paths: None });
                }
                model.mutation.status_settled();
            }
        }
        let epoch = model.mutation.epoch();
        if view.diff_refresh.epoch() != epoch {
            view.diff_refresh = DiffRefresh::WaitingForStatus { epoch, focus: None };
        }
        // A later status publication can change which files a directory contains.
        let mutation = view.mutation.capture(self.page, event, input, model);
        let toggle_tree = match self.page {
            Page::Changes | Page::CommitFiles => event == Event::ToggleView,
            Page::Sidebar => input.event == "toggle-layout",
            Page::History => false,
        };
        if toggle_tree {
            tree_mode = tree_mode.toggled();
            output.requests.push(HostRequest::ConfigureView {
                options: json!({"git-view": tree_mode.as_str()}),
            });
        }
        let (request, received_files) = model.load_request(self.page, event, input)?;
        let watch = request
            .watch()
            .expect("the Git page load has an observable source");
        if event == Event::FilterChanged {
            let query = input.query.as_ref().context("Filter query is required")?;
            view.filter = if publishes_worktree {
                PathFilter::compile(query, Case::Sensitive)?
            } else {
                PathFilter::unscoped(Filter::compile(query, Case::Sensitive)?)
            };
        }
        if event == Event::ViewLeaving {
            self.operation_completions.extend(view.cancel_operations());
            view.diff_refresh = match std::mem::take(&mut view.diff_refresh) {
                DiffRefresh::Current { epoch } => DiffRefresh::Current { epoch },
                DiffRefresh::WaitingForStatus { epoch, .. }
                | DiffRefresh::LoadingDiffs { epoch, .. } => {
                    DiffRefresh::WaitingForStatus { epoch, focus: None }
                }
            };
            view.load = None;
            view.browser.leave();
            for browser in &mut view.diffs {
                browser.leave();
            }
        } else {
            let mut comparison_paths =
                if view.load.as_ref().is_some_and(|load| load.is_stale(model)) {
                    view.load.take().and_then(|load| load.comparison_paths)
                } else {
                    None
                };
            if matches!(
                event,
                Event::Refresh | Event::Init | Event::ViewEntered | Event::ViewCloned
            ) || (view.load.is_none()
                && browser::changed(event, input, |changed| changed == &watch))
                || (matches!(model.result, LoadResult::Unloaded) && view.load.is_none())
                || (matches!(model.mutation, MutationState::RefreshingStatus { .. })
                    && view.load.is_none())
            {
                if sidebar && event == Event::Refresh {
                    comparison_paths =
                        serde_json::from_value::<Vec<String>>(input.argument.clone())
                            .ok()
                            .map(|paths| {
                                let mut combined = view
                                    .load
                                    .take()
                                    .and_then(|load| load.comparison_paths)
                                    .or(comparison_paths)
                                    .unwrap_or_default();
                                combined.extend(paths);
                                combined
                            });
                }
                view.start_load(
                    model,
                    &self.services,
                    &request,
                    comparison_paths,
                    &mut output,
                );
            }
            comparison_refresh = view
                .poll_load(model, self.page, &self.services, &request, &mut output)?
                .or(comparison_refresh);
        }
        let rows = view.project_items(model, self.page, tree_mode, event, input, &mut output);
        output.display =
            Some(view.display(model, self.page, &options, input, rows, received_files));
        output.item_source_revision = model.item_source_revision();
        view.publish_worktree(model, &self.services, &mut output);
        output.watches = Some(if event == Event::ViewLeaving {
            Vec::new()
        } else {
            vec![watch]
        });
        self.page.reconcile_selection(event, input, &mut output);
        if let Some(request) = comparison_refresh {
            output.requests.push(request);
        }
        if sidebar {
            finish_mutation_update(
                view,
                model,
                mutation,
                &self.services,
                &mut output,
                &mut self.operation_completions,
            )?;
            finish_output(model, view, &mut output);
            return Ok(output);
        }
        let primary_id = output
            .selection
            .as_ref()
            .and_then(|selection| selection.primary.clone());
        view.queue_yank(model, self.page, event, input, &self.services, &mut output)?;
        let view_primary = primary_id.as_deref();
        let mut command_primary = input.selection.primary.as_deref();
        if matches!(
            event,
            Event::Open | Event::Preview | Event::Edit | Event::EditLayer
        ) && let Some(id) = command_primary
        {
            let available = match self.page {
                Page::History => model.commits.iter().any(|commit| commit.oid == id),
                Page::Changes | Page::CommitFiles => view.tree.item_path(id).is_some(),
                Page::Sidebar => unreachable!(),
            };
            if !available {
                command_primary = None;
                operation_failed(
                    input.context.operation_id.clone(),
                    zess_error::ErrorReport::message(format!("Selected item is unavailable: {id}")),
                    &mut output,
                );
            }
        }
        PreviewUpdate {
            services: &self.services,
            input,
            output: &mut output,
            view,
            model,
            options: &options,
            event,
            epoch,
        }
        .run(self.page, view_primary, command_primary)?;
        let edit = if matches!(event, Event::Edit | Event::EditLayer) {
            command_primary
                .and_then(|id| view.tree.item_path(id))
                .and_then(|item| match item {
                    ItemPath::File(path) => Some(SourceEdit {
                        path,
                        presentation: if event == Event::EditLayer {
                            SnapshotPresentation::Fullscreen
                        } else {
                            SnapshotPresentation::Editor
                        },
                    }),
                    ItemPath::Directory(_) => None,
                })
        } else {
            None
        };
        match self.page {
            Page::Changes => {
                if let Some(edit) = edit {
                    output.requests.push(HostRequest::OpenWorktreeSource {
                        path: edit.path.into(),
                        line: 0,
                        presentation: edit.presentation,
                    });
                }
            }
            Page::CommitFiles => SnapshotUpdate {
                services: &self.services,
                input,
                output: &mut output,
                completions: &mut self.operation_completions,
                event,
            }
            .run(
                &mut view.snapshot,
                &model.commit,
                view_primary,
                edit.as_ref(),
            ),
            Page::Sidebar | Page::History => {}
        }
        let target_page = match event {
            Event::PageChanges => Some(Page::Changes),
            Event::PageHistory => Some(Page::History),
            Event::Page => Some(self.page.other_tab()),
            _ => None,
        };
        if let Some(target) = target_page
            && self.page.tab() != target
        {
            output.requests.push(self.page.tab_request(target));
        }
        if self.page == Page::CommitFiles {
            output.requests.push(HostRequest::ConfigurePreview {
                header: String::new(),
                key_scope: Some("git-commit-preview".into()),
            });
        }
        view.yanks.advance(&self.services, event, &mut output);
        finish_mutation_update(
            view,
            model,
            mutation,
            &self.services,
            &mut output,
            &mut self.operation_completions,
        )?;
        finish_output(model, view, &mut output);
        Ok(output)
    }

    fn poll_operations(&mut self) -> Vec<PluginOutput> {
        Git::poll_operations(self)
    }

    fn remove_buffer_view(&mut self, buffer: BufferId, view: ViewId) {
        if let Some(mut view) = self.views.remove(&(buffer, view)) {
            self.operation_completions.extend(view.cancel_operations());
        }
    }

    fn remove_view(&mut self, id: ViewId) {
        self.views.retain(|(_, view_id), view| {
            if *view_id == id {
                self.operation_completions.extend(view.cancel_operations());
                false
            } else {
                true
            }
        });
    }
    fn remove_buffer(&mut self, id: BufferId) {
        if let Some(model) = self.models.remove(&id)
            && let MutationState::Writing { mutation, .. } = model.mutation
        {
            self.detached_mutations.push(mutation);
        }
        self.views.retain(|(buffer, _), view| {
            if *buffer == id {
                self.operation_completions.extend(view.cancel_operations());
                false
            } else {
                true
            }
        });
    }
}
