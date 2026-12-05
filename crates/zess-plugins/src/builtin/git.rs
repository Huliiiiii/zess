use std::{
    collections::{BTreeMap, BTreeSet},
    time::Instant,
};
use zess_filter::{Case, Filter};
use zess_git::SelectedPath;
use zess_git::ignore::{IgnoreDestination, IgnoreRequest};
use zess_git::mutation::{FileMutation, FileMutationRequest};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use zess_git::{
    Commit, CommitFile, CommitFileList, DiffSide, GitEntry, LineStats, PagerCommand, StagingStatus,
    WorktreeEntryStatus,
};
use zess_plugin::{
    BufferId, HostRequest, Navigation, OperationCompletion, OperationResult, PageNavigationSource,
    PluginInput, PluginOutput, PreviewContent, PreviewLayout, PreviewPane, QueryWatch,
    SnapshotPresentation, ViewId,
};
use zess_services::{QueryRequest, QueryResult};
use zess_ui::{ColumnAlignment, Display, DisplayRow};

use super::{
    Event, Services, ViewOptions,
    browser::{self, Browser, Task},
    file_actions::{Source, Target, TargetKind, Yanks},
    schedule::QueryState,
};
use zess_plugin::BufferPlugin;

mod preview;
mod snapshot;
mod tree;

use preview::PreviewUpdate;
use snapshot::{PendingSnapshot, SnapshotUpdate, SourceEdit};

use tree::{GitTree, ItemPath, LineCountState, TreeFile, TreeFiles, ViewMode, line_stats_cells};

#[cfg(test)]
mod history_preview_tests;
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
            ViewMode::parse(page, options)?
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
        let watches = if Event::parse(&input.event) == Event::ViewLeaving {
            Vec::new()
        } else {
            vec![QueryWatch {
                operation: "git.decorations".into(),
                argument: json!({}),
            }]
        };
        let mut output = PluginOutput {
            watches: Some(watches),
            ..PluginOutput::default()
        };
        if browser::changed(Event::parse(&input.event), input, "git.decorations", None) {
            output.requests.push(HostRequest::Action {
                name: "git.refresh-gutter".into(),
                argument: Value::Null,
            });
        }
        Ok(output)
    }
}

#[derive(Default)]
struct HistoryPreview {
    column_alignment: ColumnAlignment,
    published_alignment: ColumnAlignment,
    state: QueryState<String>,
    navigation: super::schedule::NavigationDebounce,
    published: Option<HistorySummary>,
    source_loading: bool,
    focus_on_ready: bool,
}

struct HistorySummary {
    commit: String,
    info: Vec<DisplayRow>,
    summary: Vec<DisplayRow>,
    files: Option<CommitFileList>,
    totals: ChangeTotals,
}

impl HistoryPreview {
    fn status(&self, selected: Option<&str>, loading: bool) -> serde_json::Value {
        if let Some(summary) = &self.published
            && (selected == Some(summary.commit.as_str()) || selected.is_none() && loading)
        {
            return summary.totals.status(loading);
        }
        if selected.is_none() && !loading {
            return ChangeTotals::from_files(std::iter::empty()).status(false);
        }
        ChangeTotals::Unknown.status(loading)
    }

    fn update(
        &mut self,
        services: &Services,
        event: Event,
        input: &PluginInput,
        commit: Option<&Commit>,
        output: &mut PluginOutput,
    ) -> Result<()> {
        self.advance(services, event, input, commit, output, Instant::now())
    }

    fn advance(
        &mut self,
        services: &Services,
        event: Event,
        input: &PluginInput,
        commit: Option<&Commit>,
        output: &mut PluginOutput,
        now: Instant,
    ) -> Result<()> {
        if event == Event::ViewLeaving {
            self.state = QueryState::default();
            self.navigation = super::schedule::NavigationDebounce::default();
            self.focus_on_ready = false;
            return Ok(());
        }
        let ready_at = self.navigation.update(event, input, now)?;
        let selected = commit.map(|commit| commit.oid.as_str());
        let loading = output
            .display
            .as_ref()
            .is_some_and(|display| display.loading);
        let mut changed = self.state.query().map(String::as_str) != selected;
        if changed || (ready_at.is_some() && event != Event::Preview) {
            self.focus_on_ready = false;
        }
        if changed || event == Event::Refresh {
            self.state = if let Some(commit) = selected {
                QueryState::Waiting {
                    query: commit.to_owned(),
                    ready_at: if matches!(
                        event,
                        Event::Preview | Event::ViewEntered | Event::Refresh
                    ) {
                        now
                    } else if let Some(ready_at) = ready_at {
                        ready_at
                    } else {
                        now.checked_add(input.preview_debounce)
                            .context("preview debounce exceeds the supported time range")?
                    },
                }
            } else {
                QueryState::default()
            };
        }
        if selected.is_none() && !loading {
            if self.published.take().is_some() {
                changed = true;
            }
        }
        if let Some(ready_at) = ready_at
            && ready_at > now
        {
            self.state.defer(ready_at);
        }
        if let QueryState::Waiting {
            ready_at: deadline, ..
        } = &mut self.state
        {
            if matches!(event, Event::Preview | Event::ViewEntered | Event::Refresh) {
                *deadline = now;
            } else if let Some(ready_at) = ready_at {
                *deadline = ready_at;
            }
        }
        changed |= self.source_loading != loading;
        self.source_loading = loading;
        if let QueryState::Waiting { query, ready_at } = &self.state
            && *ready_at <= now
        {
            self.state = QueryState::Running {
                query: query.clone(),
                task: Task::start(
                    services,
                    QueryRequest::CommitFiles {
                        commit: query.clone(),
                    },
                )?,
            };
            changed = true;
        }
        if let QueryState::Running { query, task } = &mut self.state {
            let summary = match task.poll() {
                Ok(Some(QueryResult::CommitFiles(list))) => {
                    let totals = ChangeTotals::from_commit(&list);
                    let files = &list.files;
                    let label = if files.len() == 1 { "file" } else { "files" };
                    let mut summary = DisplayRow {
                        text: format!("{} {label}", files.len()),
                        ..DisplayRow::default()
                    };
                    if let ChangeTotals::Ready(counts) = &totals {
                        summary.cells.extend(line_stats_cells(LineStats {
                            additions: counts.additions,
                            deletions: counts.deletions,
                        }));
                        if counts.unknown_files > 0 {
                            let label = if counts.unknown_files == 1 {
                                "file"
                            } else {
                                "files"
                            };
                            summary
                                .text
                                .push_str(&format!(", {} binary {label}", counts.unknown_files));
                        }
                    }
                    let mut summary_rows = vec![summary];
                    if let Some(warning) = &list.path_warning {
                        summary_rows.push(DisplayRow {
                            text: warning.clone(),
                            style: "warning".into(),
                            ..DisplayRow::default()
                        });
                    }
                    if let Some(error) = &list.line_count_error {
                        summary_rows.push(DisplayRow {
                            text: error.clone(),
                            style: "error".into(),
                            ..DisplayRow::default()
                        });
                    }
                    summary_rows.push(DisplayRow::default());
                    for file in files {
                        let file = TreeFile::Committed(file);
                        let path = match file.original_path() {
                            Some(original) => format!("{original} → {}", file.path()),
                            None => file.path().to_owned(),
                        };
                        let cells = match file.line_stats() {
                            Some(stats) => line_stats_cells(stats),
                            None => vec![zess_ui::DisplayCell {
                                spans: vec![zess_ui::Span {
                                    base_style: None,
                                    text: if list.line_count_error.is_some() {
                                        "count failed"
                                    } else {
                                        "binary"
                                    }
                                    .into(),
                                    style: "comment".into(),
                                }],
                            }],
                        };
                        summary_rows.push(DisplayRow {
                            id: file.path().to_owned(),
                            text: path,
                            prefix: file.status_prefix(false),
                            cells,
                            style: file.style().into(),
                            ..DisplayRow::default()
                        });
                    }
                    Some((summary_rows, Some(list), totals))
                }
                Ok(Some(_)) => bail!("commit summary query returned another kind of result"),
                Ok(None) => None,
                Err(error) => {
                    let summary = vec![DisplayRow {
                        text: format!("{error:#}"),
                        style: "error".into(),
                        ..DisplayRow::default()
                    }];
                    Some((summary, None, ChangeTotals::Unavailable))
                }
            };
            if let Some((summary, files, totals)) = summary {
                let info = commit
                    .map(|commit| {
                        let mut rows = vec![
                            DisplayRow {
                                text: commit.oid.clone(),
                                style: "constant".into(),
                                ..DisplayRow::default()
                            },
                            DisplayRow {
                                text: format!("Author: {}", commit.author),
                                ..DisplayRow::default()
                            },
                            DisplayRow {
                                text: format!("Date:   {}", commit.date),
                                ..DisplayRow::default()
                            },
                            DisplayRow::default(),
                        ];
                        rows.extend(commit.message.lines().map(|line| DisplayRow {
                            text: line.to_owned(),
                            ..DisplayRow::default()
                        }));
                        rows
                    })
                    .unwrap_or_default();
                self.published = Some(HistorySummary {
                    commit: query.clone(),
                    info,
                    summary,
                    files,
                    totals,
                });
                self.state = QueryState::Idle {
                    query: Some(query.clone()),
                };
                changed = true;
            }
        }
        if changed
            || self.column_alignment != self.published_alignment
            || matches!(
                event,
                Event::Init | Event::ViewEntered | Event::ViewCloned | Event::Preview
            )
        {
            self.published_alignment = self.column_alignment;
            let loading = !matches!(self.state, QueryState::Idle { .. });
            if event == Event::Preview && loading {
                self.focus_on_ready = true;
            }
            let focus_on_ready = !loading && std::mem::take(&mut self.focus_on_ready);
            let path = self
                .published
                .as_ref()
                .map(|summary| summary.commit.clone())
                .unwrap_or_default();
            output.requests.push(HostRequest::PreviewGroup {
                panes: vec![
                    PreviewPane::View {
                        id: "commit-info".into(),
                        path: path.clone(),
                        header: "Commit".into(),
                        key_scope: Some("git-history-preview".into()),
                        loading: false,
                        content: PreviewContent::Rows {
                            rows: self
                                .published
                                .as_ref()
                                .map(|summary| summary.info.clone())
                                .unwrap_or_default(),
                            column_alignment: ColumnAlignment::None,
                        },
                    },
                    PreviewPane::View {
                        id: "commit-summary".into(),
                        path,
                        header: "Files changed".into(),
                        key_scope: Some("git-history-preview".into()),
                        loading,
                        content: PreviewContent::Items {
                            rows: self
                                .published
                                .as_ref()
                                .map(|summary| summary.summary.clone())
                                .unwrap_or_default(),
                            column_alignment: self.column_alignment,
                        },
                    },
                ],
                layout: PreviewLayout::Rows,
                focus: event == Event::Preview || focus_on_ready,
            });
        }
        let after_ms = match &self.state {
            QueryState::Waiting { ready_at, .. } => {
                Some(ready_at.saturating_duration_since(now).as_millis() as u64)
            }
            QueryState::Running { .. } => Some(50),
            QueryState::Idle { .. } => None,
        };
        if let Some(after_ms) = after_ms {
            output.requests.push(HostRequest::Schedule { after_ms });
        }
        Ok(())
    }
}

#[derive(Default)]
enum ChangeTotals {
    #[default]
    Unknown,
    Ready(Counts),
    Failed(String),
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

    fn from_commit(list: &CommitFileList) -> Self {
        match &list.line_count_error {
            Some(error) => Self::Failed(format!("git.commit-files: {error}")),
            None => Self::from_files(
                list.files
                    .iter()
                    .map(|file| (file.path.as_str(), file.line_stats())),
            ),
        }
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
    Failed(String),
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

fn operation_failed(operation_id: Option<String>, message: String, output: &mut PluginOutput) {
    complete_operation(
        operation_id,
        OperationResult::Failed {
            message: message.clone(),
        },
        output,
    );
    output.requests.push(HostRequest::Message { text: message });
}

enum MutationOperation {
    Files {
        operation: FileMutation,
        paths: Vec<String>,
    },
    Ignore(IgnoreDestination),
}

struct RunningMutation {
    task: zess_services::FileMutationTask,
    operation: MutationOperation,
    operation_id: Option<String>,
}

impl RunningMutation {
    fn poll(&mut self, services: &Services) -> Option<PluginOutput> {
        let result = self.task.poll()?;
        let operation_id = self.operation_id.take();
        if matches!(
            self.operation,
            MutationOperation::Ignore(_)
                | MutationOperation::Files {
                    operation: FileMutation::Discard,
                    ..
                }
        ) {
            services.borrow_mut().invalidate_fs();
        }
        let mut output = PluginOutput {
            changed: true,
            ..PluginOutput::default()
        };
        match result {
            Ok(()) => {
                complete_operation(operation_id, OperationResult::Completed, &mut output);
                if let MutationOperation::Ignore(destination) = &self.operation {
                    let text = match destination {
                        IgnoreDestination::Repository => "Ignore rules added to .gitignore",
                        IgnoreDestination::Local => {
                            "Ignore rules added to repository-local info/exclude"
                        }
                    };
                    output
                        .requests
                        .push(HostRequest::Message { text: text.into() });
                }
            }
            Err(message) => operation_failed(operation_id, message.clone(), &mut output),
        }
        Some(output)
    }
}

enum MutationState {
    Idle {
        epoch: u64,
    },
    Writing {
        epoch: u64,
        mutation: RunningMutation,
    },
    RefreshingStatus {
        epoch: u64,
        paths: Option<Vec<String>>,
    },
}

impl Default for MutationState {
    fn default() -> Self {
        Self::Idle { epoch: 0 }
    }
}

impl MutationState {
    fn epoch(&self) -> u64 {
        match self {
            Self::Idle { epoch }
            | Self::Writing { epoch, .. }
            | Self::RefreshingStatus { epoch, .. } => *epoch,
        }
    }

    fn start(
        &mut self,
        task: Result<zess_services::FileMutationTask>,
        operation: MutationOperation,
        operation_id: Option<String>,
        output: &mut PluginOutput,
    ) {
        let Self::Idle { epoch } = self else {
            unreachable!("a mutation starts only from a settled status snapshot");
        };
        match task {
            Ok(task) => {
                *self = Self::Writing {
                    epoch: *epoch,
                    mutation: RunningMutation {
                        task,
                        operation,
                        operation_id,
                    },
                }
            }
            Err(error) => operation_failed(operation_id, format!("{error:#}"), output),
        }
    }

    fn start_files(
        &mut self,
        services: &Services,
        request: FileMutationRequest,
        operation_id: Option<String>,
        output: &mut PluginOutput,
    ) {
        let operation = MutationOperation::Files {
            operation: request.operation,
            paths: request
                .entries
                .iter()
                .flat_map(|entry| std::iter::once(&entry.path).chain(entry.original_path.as_ref()))
                .cloned()
                .collect(),
        };
        self.start(
            services.borrow().start_file_mutation(request),
            operation,
            operation_id,
            output,
        );
    }

    fn poll(&mut self, services: &Services) -> Option<PluginOutput> {
        let Self::Writing { epoch, mutation } = self else {
            return None;
        };
        let output = mutation.poll(services)?;
        let paths = match &mut mutation.operation {
            MutationOperation::Files { paths, .. } => Some(std::mem::take(paths)),
            MutationOperation::Ignore(_) => None,
        };
        *self = Self::RefreshingStatus {
            epoch: *epoch + 1,
            paths,
        };
        Some(output)
    }

    fn status_settled(&mut self) -> Option<Vec<String>> {
        if let Self::RefreshingStatus { epoch, paths } = self {
            let paths = paths.take();
            *self = Self::Idle { epoch: *epoch };
            paths
        } else {
            None
        }
    }
}

#[derive(Default)]
struct Model {
    entries: Vec<GitEntry>,
    commits: Vec<Commit>,
    files: Vec<CommitFile>,
    commit: String,
    path_warning: Option<String>,
    result: LoadResult,
    revision: u64,
    load_generation: u64,
    published_generation: u64,
    totals: ChangeTotals,
    mutation: MutationState,
}

#[derive(Default)]
struct GitView {
    options: ViewOptions<GitOptions>,
    filter: Filter,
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
}

struct GitLoad {
    task: Task,
    epoch: u64,
    generation: u64,
    published_revision: u64,
    comparison_paths: Option<BTreeSet<String>>,
}

#[derive(Default)]
enum MutationIntent {
    #[default]
    Idle,
    WaitingForStatus {
        pending: PendingMutation,
        operation_id: Option<String>,
    },
    ConfirmingDiscard(DiscardConfirmation),
}

impl MutationIntent {
    fn cancel(self) -> Option<OperationCompletion> {
        let operation_id = match self {
            Self::Idle => None,
            Self::WaitingForStatus { operation_id, .. } => operation_id,
            Self::ConfirmingDiscard(pending) => pending.operation_id,
        }?;
        Some(OperationCompletion {
            operation_id,
            result: OperationResult::Cancelled,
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

enum FileAction {
    Explicit(FileMutation),
    ToggleStage,
}

enum PendingMutation {
    Files {
        action: FileAction,
        paths: Vec<SelectedPath>,
    },
    Ignore(IgnoreRequest),
}

fn selected_paths(
    selection: &zess_plugin::ItemSelection,
    files_only: bool,
) -> Result<Vec<SelectedPath>> {
    let ids = if selection.selected.is_empty() {
        selection.primary.as_slice()
    } else {
        selection.selected.as_slice()
    };
    let mut paths = Vec::new();
    for id in ids {
        let (path, directory) = match ItemPath::parse(id) {
            Some(ItemPath::File(path)) => (path, false),
            Some(ItemPath::Directory(_)) if files_only => continue,
            Some(ItemPath::Directory(path)) => (path, true),
            None => bail!("Selected path is unavailable: {id}"),
        };
        paths.push(SelectedPath {
            path: path.into(),
            directory,
        });
    }
    if files_only && paths.is_empty() {
        bail!("Select a Git file");
    }
    Ok(paths)
}

fn entry_matches_path(entry: &GitEntry, path: &SelectedPath) -> bool {
    if path.directory {
        entry
            .path
            .strip_prefix(&path.path)
            .is_some_and(|suffix| suffix.starts_with('/'))
    } else {
        entry.path == path.path
    }
}

struct DiscardConfirmation {
    operation_id: Option<String>,
    purpose: String,
    epoch: u64,
    request: FileMutationRequest,
}

fn cancelled_operation(operation_id: Option<String>) -> Option<OperationCompletion> {
    operation_id.map(|operation_id| OperationCompletion {
        operation_id,
        result: OperationResult::Cancelled,
    })
}

fn finish_output(model: &Model, view: &GitView, output: &mut PluginOutput) {
    let display = output.display.as_mut().unwrap();
    if let Some(load) = &view.load {
        display.status["git"]["query_id"] = load.generation.into();
    }
    if let MutationState::Writing { epoch, mutation } = &model.mutation {
        display.loading = true;
        display.status["git"]["write_epoch"] = (*epoch).into();
        if let Some(command) = mutation.task.command() {
            display.status["git"]["write_command"] = command.into();
        }
    }
    if view.load.is_some() || matches!(model.mutation, MutationState::Writing { .. }) {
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
            if let Some(output) = mutation.poll(&self.services) {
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
    fn rebuilds_page_projection(&self) -> bool {
        match self.page {
            Page::Changes | Page::History | Page::CommitFiles => true,
            Page::Sidebar => false,
        }
    }

    fn validate_view_options(&self, options: &Value) -> Result<()> {
        GitOptions::parse(self.page, options).map(|_| ())
    }

    fn update(&mut self, input: &PluginInput) -> Result<PluginOutput> {
        let event = Event::parse(&input.event);
        let sidebar = self.page == Page::Sidebar;
        let selection = &input.selection;
        let operation = match (self.page, event) {
            (Page::Changes | Page::Sidebar, Event::Stage) => Some(FileMutation::Stage),
            (Page::Changes | Page::Sidebar, Event::Unstage) => Some(FileMutation::Unstage),
            (Page::Changes | Page::Sidebar, Event::Discard) => Some(FileMutation::Discard),
            _ => None,
        };
        let pending_mutation = if let Some(operation) = operation {
            Some(PendingMutation::Files {
                action: FileAction::Explicit(operation),
                paths: selected_paths(selection, sidebar)?,
            })
        } else if sidebar && event == Event::ApplyFiles {
            Some(PendingMutation::Files {
                action: FileAction::ToggleStage,
                paths: selected_paths(selection, true)?,
            })
        } else if self.page == Page::Changes && matches!(event, Event::Ignore | Event::Exclude) {
            Some(PendingMutation::Ignore(IgnoreRequest {
                destination: if event == Event::Ignore {
                    IgnoreDestination::Repository
                } else {
                    IgnoreDestination::Local
                },
                paths: selected_paths(selection, false)?,
            }))
        } else {
            None
        };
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
        if let Some(completion) = model.mutation.poll(&self.services) {
            // View requests can fail independently of the completed write.
            self.completed_mutations.push(completion);
            output.changed = true;
        }
        let epoch = model.mutation.epoch();
        if view.diff_refresh.epoch() != epoch {
            view.diff_refresh = DiffRefresh::WaitingForStatus { epoch, focus: None };
        }
        let confirmation = input.argument["confirmation"].as_str();
        if event == Event::LayerResult
            && matches!(self.page, Page::Changes | Page::Sidebar)
            && (confirmation.is_some()
                || matches!(view.mutation, MutationIntent::ConfirmingDiscard(_)))
        {
            anyhow::ensure!(
                matches!(&view.mutation, MutationIntent::ConfirmingDiscard(pending)
                    if input.argument["purpose"] == pending.purpose
                        && pending.operation_id.as_deref() == confirmation),
                "Git discard confirmation expired; run discard again"
            );
            let MutationIntent::ConfirmingDiscard(pending) = std::mem::take(&mut view.mutation)
            else {
                unreachable!();
            };
            if input.argument["cancelled"] != true
                && input.argument["text"]
                    .as_str()
                    .is_some_and(|text| text.trim() == "yes")
            {
                if matches!(model.mutation, MutationState::Idle { .. }) && pending.epoch == epoch {
                    model.mutation.start_files(
                        &self.services,
                        pending.request,
                        pending.operation_id,
                        &mut output,
                    );
                } else {
                    operation_failed(
                        pending.operation_id,
                        "Git status changed; retry the file operation".into(),
                        &mut output,
                    );
                }
            } else {
                self.operation_completions
                    .extend(cancelled_operation(pending.operation_id));
            }
        }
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
        let mut received_files = false;
        let mut sidebar_comparison_refresh = None;
        let request = match self.page {
            Page::Changes | Page::Sidebar => QueryRequest::Status {},
            Page::History => QueryRequest::Log {},
            Page::CommitFiles => {
                if let Some(commit) = input.argument["commit"].as_str() {
                    model.commit = commit.into();
                    if matches!(event, Event::Init | Event::ViewEntered)
                        && input
                            .argument
                            .get("files")
                            .is_some_and(|files| !files.is_null())
                    {
                        let list = serde_json::from_value(input.argument.clone())?;
                        model.totals = ChangeTotals::from_commit(&list);
                        model.files = list.files;
                        model.path_warning = list.path_warning;
                        received_files = true;
                        model.result = LoadResult::Ready;
                        model.revision += 1;
                    }
                }
                QueryRequest::CommitFiles {
                    commit: model.commit.clone(),
                }
            }
        };
        if event == Event::FilterChanged {
            view.filter = Filter::compile(
                input.query.as_ref().context("Filter query is required")?,
                Case::Sensitive,
            )?;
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
            let mut comparison_paths = if view.load.as_ref().is_some_and(|load| {
                load.epoch != epoch
                    || load.generation < model.published_generation
                    || (load.generation == model.published_generation
                        && load.published_revision != model.revision)
            }) {
                view.load.take().and_then(|load| load.comparison_paths)
            } else {
                None
            };
            if matches!(
                event,
                Event::Refresh | Event::Init | Event::ViewEntered | Event::ViewCloned
            ) || (view.load.is_none()
                && browser::changed(event, input, request.operation(), None))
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
                model.load_generation += 1;
                match Task::start(&self.services, request.clone()) {
                    Ok(task) => {
                        view.load = Some(GitLoad {
                            task,
                            epoch,
                            generation: model.load_generation,
                            published_revision: model.revision,
                            comparison_paths,
                        });
                    }
                    Err(error) => {
                        view.load = None;
                        model.published_generation = model.load_generation;
                        model.result =
                            LoadResult::Failed(format!("{}: {error:#}", request.operation()));
                        model.totals = ChangeTotals::Unavailable;
                        let _ = model.mutation.status_settled();
                        model.revision += 1;
                        output.changed = true;
                    }
                }
            }
            if let Some(load) = &mut view.load {
                let result = load.task.poll();
                match result {
                    Ok(Some(result)) => {
                        model.totals = match (self.page, result) {
                            (
                                Page::Changes | Page::Sidebar,
                                QueryResult::Status {
                                    entries,
                                    path_warning,
                                    line_count_error,
                                },
                            ) => {
                                model.entries = entries;
                                model.path_warning = path_warning;
                                match line_count_error {
                                    Some(error) => ChangeTotals::Failed(format!(
                                        "{}: {error}",
                                        request.operation()
                                    )),
                                    None => ChangeTotals::from_files(
                                        model
                                            .entries
                                            .iter()
                                            .map(|entry| (entry.path.as_str(), entry.line_stats)),
                                    ),
                                }
                            }
                            (Page::History, QueryResult::Log { commits }) => {
                                model.commits = commits;
                                ChangeTotals::default()
                            }
                            (Page::CommitFiles, QueryResult::CommitFiles(list)) => {
                                let totals = ChangeTotals::from_commit(&list);
                                model.files = list.files;
                                model.path_warning = list.path_warning;
                                totals
                            }
                            _ => bail!("Git query returned another kind of result"),
                        };
                        model.published_generation = load.generation;
                        let mut comparison_paths = load.comparison_paths.take();
                        view.load = None;
                        model.result = LoadResult::Ready;
                        if let Some(paths) = model.mutation.status_settled() {
                            comparison_paths.get_or_insert_default().extend(paths);
                        }
                        model.revision += 1;
                        output.changed = true;
                        sidebar_comparison_refresh = sidebar.then(|| json!(comparison_paths));
                    }
                    Ok(None) => {
                        if matches!(self.page, Page::Changes | Page::Sidebar)
                            && let Some(progress) = load.task.status_progress()?
                        {
                            model.entries = progress.entries;
                            model.path_warning = progress.path_warning;
                            model.published_generation = load.generation;
                            model.result = LoadResult::Partial;
                            model.revision += 1;
                            load.published_revision = model.revision;
                            output.changed = true;
                        }
                    }
                    Err(error) => {
                        model.published_generation = load.generation;
                        view.load = None;
                        model.result =
                            LoadResult::Failed(format!("{}: {error:#}", request.operation()));
                        model.totals = ChangeTotals::Unavailable;
                        let _ = model.mutation.status_settled();
                        model.revision += 1;
                        output.changed = true;
                    }
                }
            }
        }
        let rows = if self.page == Page::History {
            model
                .commits
                .iter()
                .map(|commit| DisplayRow {
                    id: commit.oid.clone(),
                    text: format!(
                        "{} {}",
                        &commit.oid[..8.min(commit.oid.len())],
                        commit.message.lines().next().unwrap_or("")
                    ),
                    ..DisplayRow::default()
                })
                .filter(|row| view.filter.is_match(&row.text))
                .collect()
        } else {
            let files = match self.page {
                Page::Changes => TreeFiles::Changes(&model.entries),
                Page::Sidebar => TreeFiles::Sidebar(&model.entries),
                Page::CommitFiles => TreeFiles::Commit(&model.files),
                Page::History => unreachable!(),
            };
            view.tree.rebuild(
                files,
                tree_mode,
                model.revision,
                &view.filter,
                match (&model.result, &model.totals) {
                    (_, ChangeTotals::Failed(_)) | (LoadResult::Failed(_), _) => {
                        LineCountState::Failed
                    }
                    (LoadResult::Ready, _) => LineCountState::Ready,
                    (LoadResult::Partial | LoadResult::Unloaded, _) => LineCountState::Loading,
                },
            );
            let primary = input.view_selection().primary.as_deref();
            if sidebar && let Some(primary) = primary {
                if event == Event::Select {
                    view.tree.projection.reveal(primary);
                }
                if event != Event::FilterChanged
                    && view.tree.projection.item_path(primary).is_none()
                    && let Some(ItemPath::File(path)) = ItemPath::parse(primary)
                    && let Some(id) = view.tree.projection.sidebar_file_near(path)
                {
                    view.tree.projection.reveal(&id);
                    output.selection = Some(browser::single(Some(id)));
                }
            }
            if output.selection.is_none() {
                output.selection = view
                    .tree
                    .projection
                    .navigate(event, input.selection.primary.as_deref());
            }
            view.tree.projection.rows()
        };
        let header = match self.page {
            Page::Changes | Page::Sidebar | Page::History => String::new(),
            Page::CommitFiles => format!("Commit › {}", &model.commit[..8.min(model.commit.len())]),
        };
        let mut header = if view.filter.is_empty() || input.mode == "filter" {
            header
        } else {
            format!("{header}  /{}", view.filter.source())
        };
        let error = match (&model.result, &model.totals) {
            (LoadResult::Failed(error), _) | (_, ChangeTotals::Failed(error)) => Some(error),
            _ => None,
        };
        for diagnostic in [error, model.path_warning.as_ref()].into_iter().flatten() {
            if header.is_empty() {
                header = diagnostic.clone();
            } else {
                header.push_str("  ");
                header.push_str(diagnostic);
            }
        }
        let loading = view.load.is_some();
        let mut status = model.totals.status(loading && !received_files);
        if let Some(error) = error {
            status["error"] = error.clone().into();
        }
        output.display = Some(Display {
            title: "Git".into(),
            tabs: if sidebar {
                Vec::new()
            } else {
                [("Changes", Page::Changes), ("History", Page::History)]
                    .into_iter()
                    .map(|(label, page)| zess_ui::DisplayTab {
                        label: label.into(),
                        command: self.page.tab_command(page),
                        active: self.page.tab() == page,
                    })
                    .collect()
            },
            status_data: if sidebar {
                view.tree.projection.sidebar_status()
            } else {
                Value::Null
            },
            header,
            rows,
            rows_revision: matches!(self.page, Page::Changes | Page::CommitFiles)
                .then_some(view.tree.projection.revision),
            column_alignment: if self.page == Page::History {
                ColumnAlignment::All
            } else {
                options.column_alignment
            },
            right_inset: usize::from(matches!(self.page, Page::Changes | Page::CommitFiles)),
            status,
            loading,
            ..Display::default()
        });
        output.watches = Some(if event == Event::ViewLeaving {
            Vec::new()
        } else {
            vec![QueryWatch {
                operation: request.operation().into(),
                argument: request.argument(),
            }]
        });
        let rows = &output.display.as_ref().unwrap().rows;
        let selection = if sidebar {
            output
                .selection
                .as_ref()
                .unwrap_or_else(|| input.view_selection())
        } else {
            input.view_selection()
        };
        let first_file = if self.page != Page::History
            && (event == Event::FilterChanged
                || selection
                    .primary
                    .as_ref()
                    .is_none_or(|id| !rows.iter().any(|row| &row.id == id)))
        {
            rows.iter()
                .find(|row| matches!(ItemPath::parse(&row.id), Some(ItemPath::File(_))))
                .map(|row| row.id.clone())
        } else {
            None
        };
        browser::reconcile(event, input, &mut output);
        if let Some(id) = first_file {
            output.selection = Some(browser::single(Some(id)));
        }
        if let Some(pending) = pending_mutation {
            match (&model.mutation, &view.mutation) {
                (MutationState::Writing { .. }, _)
                | (
                    _,
                    MutationIntent::WaitingForStatus { .. } | MutationIntent::ConfirmingDiscard(_),
                ) => {
                    let text = match &pending {
                        PendingMutation::Ignore(_) => {
                            "Wait for the current Git file operation to finish"
                        }
                        PendingMutation::Files { .. } => "Git file operation is running",
                    };
                    operation_failed(input.context.operation_id.clone(), text.into(), &mut output);
                }
                _ => {
                    if let Some(operation_id) = &input.context.operation_id {
                        output.pending_operations.push(operation_id.clone());
                    }
                    view.mutation = MutationIntent::WaitingForStatus {
                        pending,
                        operation_id: input.context.operation_id.clone(),
                    };
                }
            }
        }
        if view.load.is_none()
            && matches!(model.mutation, MutationState::Idle { .. })
            && matches!(view.mutation, MutationIntent::WaitingForStatus { .. })
        {
            let MutationIntent::WaitingForStatus {
                pending,
                operation_id,
            } = std::mem::take(&mut view.mutation)
            else {
                unreachable!();
            };
            let paths = match &pending {
                PendingMutation::Files { paths, .. }
                | PendingMutation::Ignore(IgnoreRequest { paths, .. }) => paths,
            };
            let missing = paths
                .iter()
                .find(|path| {
                    !model
                        .entries
                        .iter()
                        .any(|entry| entry_matches_path(entry, path))
                })
                .map(|path| format!("Selected path is unavailable: {}", path.path));
            match (&model.result, missing, pending) {
                (LoadResult::Ready, Some(message), _) => {
                    operation_failed(operation_id, message, &mut output)
                }
                (LoadResult::Ready, None, PendingMutation::Ignore(request)) => {
                    let operation = MutationOperation::Ignore(request.destination);
                    model.mutation.start(
                        self.services.borrow().start_ignore(request),
                        operation,
                        operation_id,
                        &mut output,
                    );
                }
                (LoadResult::Ready, None, PendingMutation::Files { action, paths }) => {
                    let entries = model
                        .entries
                        .iter()
                        .filter(|entry| paths.iter().any(|path| entry_matches_path(entry, path)))
                        .collect::<Vec<_>>();
                    if entries
                        .iter()
                        .any(|entry| entry.staging_status() == StagingStatus::Conflict)
                    {
                        operation_failed(
                            operation_id,
                            "Cannot change a selection containing unresolved conflicts".into(),
                            &mut output,
                        );
                    } else {
                        let operation = match action {
                            FileAction::Explicit(operation) => operation,
                            FileAction::ToggleStage => {
                                if entries
                                    .iter()
                                    .any(|entry| entry.has_changes(DiffSide::Unstaged))
                                {
                                    FileMutation::Stage
                                } else {
                                    FileMutation::Unstage
                                }
                            }
                        };
                        let entries = entries
                            .into_iter()
                            .filter(|entry| match operation {
                                FileMutation::Stage | FileMutation::Discard => {
                                    entry.has_changes(DiffSide::Unstaged)
                                }
                                FileMutation::Unstage => entry.has_changes(DiffSide::Staged),
                            })
                            .cloned()
                            .collect::<Vec<_>>();
                        if entries.is_empty() {
                            operation_failed(
                                operation_id,
                                "No changes on the selected side".into(),
                                &mut output,
                            );
                        } else {
                            let request = FileMutationRequest { operation, entries };
                            if operation == FileMutation::Discard {
                                let tracked = request
                                    .entries
                                    .iter()
                                    .filter(|entry| entry.status != WorktreeEntryStatus::Untracked)
                                    .map(|entry| format!("{:?}", entry.path))
                                    .collect::<Vec<_>>();
                                let untracked = request
                                    .entries
                                    .iter()
                                    .filter(|entry| entry.status == WorktreeEntryStatus::Untracked)
                                    .map(|entry| format!("{:?}", entry.path))
                                    .collect::<Vec<_>>();
                                let mut actions = Vec::new();
                                if !tracked.is_empty() {
                                    actions.push(format!(
                                        "Restore working tree from index: {}",
                                        tracked.join(", ")
                                    ));
                                }
                                if !untracked.is_empty() {
                                    actions.push(format!(
                                        "Delete untracked files: {}",
                                        untracked.join(", ")
                                    ));
                                }
                                let purpose =
                                    format!("{}. Type yes to confirm", actions.join("; "));
                                output.requests.push(HostRequest::MiniBuffer {
                                    purpose: purpose.clone(),
                                    text: String::new(),
                                    key_scope: None,
                                    confirmation: operation_id.clone(),
                                });
                                view.mutation =
                                    MutationIntent::ConfirmingDiscard(DiscardConfirmation {
                                        operation_id,
                                        purpose,
                                        epoch,
                                        request,
                                    });
                            } else {
                                model.mutation.start_files(
                                    &self.services,
                                    request,
                                    operation_id,
                                    &mut output,
                                );
                            }
                        }
                    }
                }
                _ => operation_failed(
                    operation_id,
                    "Cannot change files while Git status is unavailable".into(),
                    &mut output,
                ),
            }
        }
        if sidebar {
            if let Some(argument) = sidebar_comparison_refresh {
                output.requests.push(HostRequest::Action {
                    name: "git.refresh-comparison".into(),
                    argument,
                });
            }
            finish_output(model, view, &mut output);
            return Ok(output);
        }
        let primary_id = output
            .selection
            .as_ref()
            .and_then(|selection| selection.primary.clone());
        if matches!(
            event,
            Event::YankPath
                | Event::YankAbsolutePath
                | Event::YankName
                | Event::YankContent
                | Event::YankDiff
        ) {
            let targets = input
                .selection
                .selected
                .iter()
                .map(|id| {
                    let item = view
                        .tree
                        .projection
                        .item_path(id)
                        .with_context(|| format!("Selected path is unavailable: {id}"))?;
                    let (path, kind) = match item {
                        ItemPath::Directory(path) => (path, TargetKind::Directory),
                        ItemPath::File(path) => (
                            path,
                            TargetKind::File {
                                source: if self.page == Page::CommitFiles {
                                    Source::Commit(model.commit.clone())
                                } else {
                                    Source::Worktree
                                },
                                original_path: view
                                    .tree
                                    .projection
                                    .original_path(id)
                                    .map(str::to_owned),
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
            view.yanks
                .queue(&self.services, event, input, targets, &mut output)?;
        }
        let view_primary = primary_id.as_deref();
        let mut command_primary = input.selection.primary.as_deref();
        if matches!(
            event,
            Event::Open | Event::Preview | Event::Edit | Event::EditLayer
        ) && let Some(id) = command_primary
        {
            let available = match self.page {
                Page::History => model.commits.iter().any(|commit| commit.oid == id),
                Page::Changes | Page::CommitFiles => view.tree.projection.item_path(id).is_some(),
                Page::Sidebar => unreachable!(),
            };
            if !available {
                command_primary = None;
                operation_failed(
                    input.context.operation_id.clone(),
                    format!("Selected item is unavailable: {id}"),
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
                .and_then(|id| view.tree.projection.item_path(id))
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
