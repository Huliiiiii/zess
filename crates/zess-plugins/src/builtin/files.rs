use std::collections::{BTreeMap, BTreeSet, VecDeque};
use zess_filter::Case;
use zess_plugin::PathFilter;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use zess_plugin::{
    BufferId, FileEdit, FileTreeListing, HostRequest, ItemFilterDomain, ItemSelection, ModeId,
    OperationCompletion, PageCachePolicy, PluginInput, PluginOutput, QueryWatch, ViewId,
    WorkspaceFileEntry, WorkspaceFileTree, file_tree_parent,
};
use zess_ui::{ColumnAlignment, Display, DisplayRow};

use super::{
    Event, Services, ViewOptions,
    browser::{self, Browser, PreviewQuery, Task},
    file_actions::{Source, Target, TargetKind, Yanks},
};
use zess_plugin::BufferPlugin;

use zess_services::{DirectoryEntry as Entry, DirectoryEntryKind, QueryRequest, QueryResult};

use zess_services::FileOperation as Operation;

mod git_status;
mod operations;

use operations::{FilePrompt, FilePromptResult, RenameSession};

#[cfg(test)]
mod file_yank;

#[derive(Default)]
struct Model {
    pending: Vec<Operation>,
    directories: BTreeMap<String, Vec<Entry>>,
}

impl Model {
    fn entry(&self, path: &str) -> Option<&Entry> {
        self.directories
            .get(file_tree_parent(path))?
            .iter()
            .find(|entry| entry.path == path)
    }
}

struct FilesOptions {
    git_status: bool,
}

impl FilesOptions {
    fn parse(options: &Value) -> Result<Self> {
        let git_status = match options.get("git-status") {
            None => true,
            Some(value) => value.as_bool().context("git-status must be a boolean")?,
        };
        if options
            .get("preview-wrap")
            .is_some_and(|value| !value.is_boolean())
        {
            bail!("preview-wrap must be a boolean");
        }
        Ok(Self { git_status })
    }
}

#[derive(Default)]
struct FileView {
    options: ViewOptions<FilesOptions>,
    expanded: BTreeSet<String>,
    filter: PathFilter,
    show_ignored: bool,
    target: Option<String>,
    directories: BTreeMap<String, DirectoryRequest>,
    requested_directories: BTreeSet<String>,
    rename: Option<RenameSession>,
    browser: Browser,
    find: Option<FindSession>,
    yanks: Yanks,
    git_status: git_status::GitStatus,
}

enum DirectoryRequest {
    Running(Task),
    Settled,
    Failed,
}

fn message(text: &str) -> HostRequest {
    HostRequest::Message { text: text.into() }
}
fn settle_directory(
    model: &mut Model,
    path: &str,
    result: Result<QueryResult>,
    output: &mut PluginOutput,
) -> Result<DirectoryRequest> {
    Ok(match result {
        Ok(QueryResult::Directory {
            entries,
            path_warning,
            ..
        }) => {
            if let Some(warning) = path_warning {
                output.requests.push(message(&warning));
            }
            model.directories.insert(path.to_owned(), entries);
            output.changed = true;
            DirectoryRequest::Settled
        }
        Ok(_) => bail!("directory query returned another kind of result"),
        Err(error) => {
            model.directories.remove(path);
            output.requests.push(message(&format!("{error:#}")));
            DirectoryRequest::Failed
        }
    })
}

fn expanded_directories(model: &Model, view: &FileView) -> BTreeSet<String> {
    fn visit(model: &Model, view: &FileView, path: &str, paths: &mut BTreeSet<String>) {
        if let Some(entries) = model.directories.get(path) {
            for entry in entries {
                if entry.kind == DirectoryEntryKind::Directory
                    && (view.show_ignored || !entry.ignored)
                    && view.is_expanded(&entry.path)
                {
                    paths.insert(entry.path.clone());
                    visit(model, view, &entry.path, paths);
                }
            }
        }
    }
    let mut paths = BTreeSet::from([String::new()]);
    visit(model, view, "", &mut paths);
    paths
}

impl FileView {
    fn is_expanded(&self, path: &str) -> bool {
        self.expanded.contains(path) || self.filter.contains_scope(path)
    }

    fn directory_listing(&self, path: &str) -> FileTreeListing {
        match self.directories.get(path) {
            Some(DirectoryRequest::Settled) => FileTreeListing::Ready,
            Some(DirectoryRequest::Failed) => FileTreeListing::Failed,
            Some(DirectoryRequest::Running(_)) | None => FileTreeListing::Loading,
        }
    }

    fn update_directories(
        &mut self,
        services: &Services,
        model: &mut Model,
        event: Event,
        input: &PluginInput,
        output: &mut PluginOutput,
    ) -> Result<()> {
        if matches!(event, Event::Refresh | Event::ViewLeaving) {
            self.directories.clear();
        }
        if event == Event::ViewLeaving {
            return Ok(());
        }
        let mut paths = expanded_directories(model, self);
        paths.extend(self.requested_directories.iter().cloned());
        let visible = (event == Event::ToggleIgnored && !self.show_ignored)
            .then(|| expanded_directories(model, self));
        self.directories.retain(|path, _| {
            paths.contains(path)
                && !browser::changed(event, input, |watch| {
                    matches!(watch, QueryWatch::Directory { path: watched } if watched == path)
                })
                && visible.as_ref().is_none_or(|paths| paths.contains(path))
        });
        for (path, job) in &mut self.directories {
            let DirectoryRequest::Running(task) = job else {
                continue;
            };
            if let Some(result) = task.poll().transpose() {
                *job = settle_directory(model, path, result, output)?;
            }
        }
        let mut paths = expanded_directories(model, self);
        paths.extend(self.requested_directories.iter().cloned());
        self.directories.retain(|path, _| paths.contains(path));
        let mut running = self
            .directories
            .values()
            .filter(|job| matches!(job, DirectoryRequest::Running(_)))
            .count();
        for path in paths {
            if self.directories.contains_key(&path) {
                continue;
            }
            let query = QueryRequest::List { path: path.clone() };
            let cached = services.borrow_mut().cached_query(&query);
            let request = match cached.transpose() {
                Some(result) => settle_directory(model, &path, result, output)?,
                None if running < 4 => {
                    running += 1;
                    DirectoryRequest::Running(Task::cache_filesystem_read(services, query)?)
                }
                None => continue,
            };
            self.directories.insert(path, request);
        }
        Ok(())
    }
}

fn parent(path: &str) -> String {
    file_tree_parent(path).into()
}

struct FindSession {
    query: PathFilter,
    original_selection: ItemSelection,
    traversal: FindTraversal,
}

struct FindTraversal {
    pending: VecDeque<String>,
    tasks: BTreeMap<String, Task>,
    visited: BTreeSet<String>,
    entries: Vec<Entry>,
}

impl FindTraversal {
    fn new() -> Self {
        Self {
            pending: VecDeque::from([String::new()]),
            tasks: BTreeMap::new(),
            visited: BTreeSet::new(),
            entries: Vec::new(),
        }
    }
}

impl FindSession {
    fn new(original_selection: ItemSelection) -> Self {
        Self {
            query: PathFilter::default(),
            original_selection,
            traversal: FindTraversal::new(),
        }
    }

    fn restart(self) -> Self {
        Self {
            traversal: FindTraversal::new(),
            ..self
        }
    }

    fn advance(
        &mut self,
        services: &Services,
        model: &mut Model,
        show_ignored: bool,
        output: &mut PluginOutput,
    ) -> Result<()> {
        let previous_len = self.traversal.entries.len();
        let mut complete = Vec::new();
        for (path, task) in &mut self.traversal.tasks {
            match task.poll() {
                Ok(Some(QueryResult::Directory {
                    entries,
                    path_warning,
                    ..
                })) => {
                    if let Some(warning) = path_warning {
                        output.requests.push(message(&warning));
                    }
                    for entry in &entries {
                        if entry.ignored && !show_ignored {
                            continue;
                        }
                        if entry.kind == DirectoryEntryKind::Directory {
                            if self.query.is_in_scope(&entry.path)
                                || self.query.contains_scope(&entry.path)
                            {
                                self.traversal.pending.push_back(entry.path.clone());
                            }
                        } else if self.query.is_in_scope(&entry.path) {
                            self.traversal.entries.push(entry.clone());
                        }
                    }
                    model.directories.insert(path.clone(), entries);
                    complete.push(path.clone());
                }
                Ok(Some(_)) => bail!("file search returned another kind of result"),
                Ok(None) => {}
                Err(error) => {
                    output.requests.push(message(&format!("{error:#}")));
                    complete.push(path.clone());
                }
            }
        }
        for path in complete {
            self.traversal.tasks.remove(&path);
        }
        while self.traversal.tasks.len() < 4 {
            let Some(path) = self.traversal.pending.pop_front() else {
                break;
            };
            let task = Task::start(services, QueryRequest::List { path: path.clone() })?;
            self.traversal.visited.insert(path.clone());
            self.traversal.tasks.insert(path, task);
        }
        if self.traversal.entries.len() != previous_len {
            self.traversal
                .entries
                .sort_by(|a, b| zess_plugin::compare_file_paths(&a.path, &b.path));
        }
        Ok(())
    }

    const fn loading(&self) -> bool {
        !self.traversal.pending.is_empty() || !self.traversal.tasks.is_empty()
    }
}

pub(super) struct Files {
    services: Services,
    models: BTreeMap<BufferId, Model>,
    views: BTreeMap<(BufferId, ViewId), FileView>,
    operation_completions: Vec<OperationCompletion>,
}

impl Files {
    pub(super) const fn new(services: Services) -> Self {
        Self {
            services,
            models: BTreeMap::new(),
            views: BTreeMap::new(),
            operation_completions: Vec::new(),
        }
    }
}

impl BufferPlugin for Files {
    fn item_filter_domain(&self) -> ItemFilterDomain {
        ItemFilterDomain::WorkspacePath
    }

    fn page_cache_policy(&self) -> PageCachePolicy {
        PageCachePolicy::WorkspaceFiles
    }

    fn validate_view_options(&self, options: &Value) -> Result<()> {
        FilesOptions::parse(options).map(|_| ())
    }

    fn update(&mut self, input: &PluginInput) -> Result<PluginOutput> {
        let event = Event::parse(&input.event);
        let key = (input.buffer_id, input.view_id);
        if event == Event::ViewCloned
            && let Some(source) = input.argument["source_view"].as_u64()
            && let Some(old) = self.views.get(&(input.buffer_id, source))
        {
            self.views.insert(
                key,
                FileView {
                    expanded: old.expanded.clone(),
                    filter: old.filter.clone(),
                    show_ignored: old.show_ignored,
                    browser: Browser::cloned(),
                    ..FileView::default()
                },
            );
        }
        let view = self.views.entry(key).or_default();
        let options = view.options.resolve(&input.options, FilesOptions::parse)?;
        let model = self.models.entry(input.buffer_id).or_default();
        let old_pending = model.pending.clone();
        let mut output = PluginOutput::default();
        view.git_status.update(
            &self.services,
            event,
            input,
            options.git_status,
            &mut output,
        )?;
        let primary = input.selection.primary.as_deref();
        let selected = &input.selection.selected;
        let operation_entry = |path: &str| {
            view.find.as_ref().map_or_else(
                || model.entry(path),
                |find| {
                    find.traversal
                        .entries
                        .iter()
                        .find(|entry| entry.path == path)
                },
            )
        };
        let current = primary.and_then(operation_entry);
        match event {
            Event::Init | Event::Navigate => {
                if let Some(path) = input.argument["path"].as_str() {
                    let mut directory = parent(path);
                    while !directory.is_empty() {
                        view.expanded.insert(directory.clone());
                        directory = parent(&directory);
                    }
                    view.target = Some(path.into());
                }
            }
            Event::FileDirectories => {
                view.requested_directories = match &input.resource_argument {
                    Some(zess_plugin::ResourceArgument::FileDirectories(paths)) => {
                        paths.iter().cloned().collect()
                    }
                    _ => serde_json::from_value(input.argument.clone())
                        .context("Files directory request requires paths")?,
                };
            }
            Event::Left => {
                if let Some(entry) = current {
                    if view.filter.contains_scope(&entry.path) || !view.expanded.remove(&entry.path)
                    {
                        let parent = parent(&entry.path);
                        if !parent.is_empty() {
                            output.selection = Some(browser::single(Some(parent)));
                        }
                    } else {
                        view.expanded
                            .retain(|path| !path.starts_with(&format!("{}/", entry.path)));
                    }
                }
            }
            Event::Right => {
                if let Some(entry) = current
                    && entry.kind == DirectoryEntryKind::Directory
                    && !view.filter.contains_scope(&entry.path)
                {
                    view.expanded.insert(entry.path.clone());
                }
            }
            Event::Toggle => {
                if let Some(entry) = current
                    && entry.kind == DirectoryEntryKind::Directory
                    && !view.filter.contains_scope(&entry.path)
                    && !view.expanded.remove(&entry.path)
                {
                    view.expanded.insert(entry.path.clone());
                }
            }
            Event::YankPath
            | Event::YankAbsolutePath
            | Event::YankName
            | Event::YankContent
            | Event::YankDiff => {
                let selected = selected
                    .iter()
                    .map(|path| {
                        operation_entry(path)
                            .ok_or_else(|| anyhow::anyhow!("Selected path is unavailable: {path}"))
                            .map(|entry| Target {
                                path: entry.path.clone(),
                                name: entry.name.clone(),
                                kind: if entry.kind == DirectoryEntryKind::Directory {
                                    TargetKind::Directory
                                } else {
                                    TargetKind::File {
                                        source: Source::Worktree,
                                        original_path: None,
                                    }
                                },
                            })
                    })
                    .collect::<Result<Vec<_>>>()?;
                view.yanks
                    .queue(&self.services, event, input, selected, &mut output)?;
            }
            Event::Find => {
                view.target = None;
                view.find = Some(FindSession::new(input.view_selection().clone()));
                output.requests.push(HostRequest::SetMode {
                    mode: "find".into(),
                });
                output
                    .requests
                    .push(FilePrompt::Find.request(String::new()));
            }
            Event::MiniBufferChanged
                if input.argument["purpose"]
                    .as_str()
                    .and_then(FilePrompt::from_purpose)
                    == Some(FilePrompt::Find) =>
            {
                if let Some(find) = &mut view.find {
                    let query = PathFilter::compile(
                        input.query.as_ref().context("Find query is required")?,
                        Case::Sensitive,
                    )?;
                    if find.query.scope().unwrap_or("") != query.scope().unwrap_or("") {
                        find.traversal = FindTraversal::new();
                    }
                    find.query = query;
                    output.selection = Some(ItemSelection::default());
                }
            }
            Event::LayerResult => match FilePromptResult::parse(&input.argument)? {
                Some(FilePromptResult::FindCancelled) => {
                    if let Some(find) = view.find.take() {
                        output.selection = Some(find.original_selection);
                    }
                    output.requests.push(HostRequest::SetMode {
                        mode: "normal".into(),
                    });
                }
                Some(FilePromptResult::FindAccepted) => {
                    if let Some(find) = &view.find {
                        let path = primary.filter(|path| {
                            find.traversal.entries.iter().any(|entry| {
                                entry.path == *path && find.query.is_match(&entry.path)
                            })
                        });
                        let Some(path) = path else {
                            bail!("No file selected");
                        };
                        open(&mut output, path, false);
                    }
                }
                Some(FilePromptResult::Create(text)) => model.plan_create(&self.services, text)?,
                Some(FilePromptResult::Rename(Some(text)))
                    if let Some(rename) = &mut view.rename =>
                {
                    match rename.submit(text, model, &self.services)? {
                        Some(request) => output.requests.push(request),
                        None => view.rename = None,
                    }
                }
                Some(FilePromptResult::Rename(None)) => view.rename = None,
                Some(FilePromptResult::Rename(Some(_))) | None => {}
            },
            Event::ToggleIgnored => {
                view.show_ignored = !view.show_ignored;
                view.requested_directories.clear();
                if let Some(find) = view.find.take() {
                    view.find = Some(find.restart());
                }
            }
            Event::FilterChanged => {
                view.filter = PathFilter::compile(
                    input.query.as_ref().context("Filter query is required")?,
                    Case::Sensitive,
                )?;
                view.target = None;
            }
            Event::Select => view.target = None,
            Event::Open => {
                if let Some(entry) = current
                    && entry.kind != DirectoryEntryKind::Directory
                {
                    open(&mut output, &entry.path, false);
                }
            }
            Event::Edit | Event::EditLayer => {
                if let Some(entry) = current
                    && entry.kind != DirectoryEntryKind::Directory
                {
                    open(&mut output, &entry.path, event == Event::EditLayer);
                }
            }
            Event::Create => {
                if let Some(path) = primary
                    && current.is_none()
                    && !model
                        .pending
                        .iter()
                        .any(|operation| operation.path() == path)
                {
                    bail!("Selected path is unavailable: {path}");
                }
                let mut directory = match current {
                    Some(entry) if entry.kind == DirectoryEntryKind::Directory => {
                        entry.path.clone()
                    }
                    Some(entry) => parent(&entry.path),
                    None => String::new(),
                };
                if !directory.is_empty() {
                    directory.push('/');
                }
                view.rename = None;
                output.requests.push(FilePrompt::Create.request(directory));
            }
            Event::Rename => {
                let targets = model.edit_targets(selected, operation_entry)?;
                if let Some(rename) = RenameSession::start(targets) {
                    output.requests.push(rename.prompt(model));
                    view.rename = Some(rename);
                } else {
                    output.requests.push(message("Select a path to rename"));
                }
            }
            Event::Delete => {
                let targets = model.edit_targets(selected, operation_entry)?;
                model.plan_delete(&self.services, targets)?;
            }
            Event::UndoPending => model.undo_pending(selected),
            Event::Save => {
                output.command_error = model.save(&self.services)?;
                if output.command_error.is_none() {
                    output.requests.push(message("Saved file operations"));
                }
            }
            _ => {}
        }
        let find_changed = event == Event::Refresh
            || browser::changed(event, input, |watch| {
                matches!(watch, QueryWatch::Directory { .. })
            });
        if find_changed && let Some(find) = view.find.take() {
            view.find = Some(find.restart());
        }
        if event == Event::Refresh {
            self.services.borrow_mut().invalidate_fs();
        }
        if event == Event::ViewLeaving {
            view.find = None;
            view.rename = None;
        }
        view.update_directories(&self.services, model, event, input, &mut output)?;
        let workspace_tree = view.find.is_none();
        let tree_loading = event != Event::ViewLeaving
            && expanded_directories(model, view)
                .iter()
                .any(|path| view.directory_listing(path) == FileTreeListing::Loading);
        if workspace_tree {
            let directories = view
                .directories
                .keys()
                .map(|path| (path.clone(), view.directory_listing(path)))
                .collect();
            output.workspace_files = Some(WorkspaceFileTree {
                expanded: view.expanded.clone(),
                show_ignored: view.show_ignored,
                directories,
                entries: view
                    .directories
                    .iter()
                    .filter_map(|(path, state)| {
                        let DirectoryRequest::Settled = state else {
                            return None;
                        };
                        let entries = model.directories.get(path)?;
                        Some((
                            path.clone(),
                            entries
                                .iter()
                                .filter(|entry| view.show_ignored || !entry.ignored)
                                .map(|entry| WorkspaceFileEntry {
                                    path: entry.path.clone(),
                                    name: entry.name.clone(),
                                    directory: entry.kind == DirectoryEntryKind::Directory,
                                })
                                .collect(),
                        ))
                    })
                    .collect(),
                pending: model
                    .pending
                    .iter()
                    .map(|op| {
                        let edit = match op {
                            Operation::Create { directory, .. } => FileEdit::Create {
                                directory: *directory,
                            },
                            Operation::Rename { to, .. } => FileEdit::Rename {
                                destination: to.clone(),
                            },
                            Operation::Delete { .. } => FileEdit::Delete,
                        };
                        (op.path().into(), edit)
                    })
                    .collect(),
                badges: options.git_status.then(|| view.git_status.badges().clone()),
                git_scan: view.git_status.shared_scan(),
            });
        }
        let rows = if let Some(find) = &mut view.find {
            find.advance(&self.services, model, view.show_ignored, &mut output)?;
            find.traversal
                .entries
                .iter()
                .filter(|entry| find.query.is_match(&entry.path))
                .map(|entry| {
                    let mut row = DisplayRow {
                        id: entry.path.clone(),
                        text: entry.path.clone(),
                        ..DisplayRow::default()
                    };
                    view.git_status.decorate(&mut row, false);
                    row
                })
                .collect()
        } else {
            Vec::new()
        };
        if let Some(target) = &view.target
            && ((workspace_tree && model.entry(target).is_some())
                || rows.iter().any(|row| &row.id == target))
        {
            output.selection = Some(browser::single(view.target.take()));
        }
        let loading = tree_loading || view.find.as_ref().is_some_and(FindSession::loading);
        output.changed |= old_pending != model.pending;
        output.modified = Some(!model.pending.is_empty());
        output.display = Some(Display {
            column_alignment: ColumnAlignment::default(),
            right_inset: 1,
            rows_revision: None,
            tabs: Vec::new(),
            title: "Files".into(),
            loading,
            header: if view.filter.is_empty() || input.mode == ModeId::FILTER || view.find.is_some()
            {
                String::new()
            } else {
                format!("/{}", view.filter.source())
            },
            rows,
            status: if model.pending.is_empty() {
                String::new()
            } else {
                zess_plugin::default_status_text(
                    "pending",
                    &[("count", model.pending.len().to_string())],
                )?
            }
            .into(),
            status_data: json!({"files": {
                "pending_count": model.pending.len(),
            }}),
        });
        let paths = view
            .directories
            .keys()
            .chain(view.find.iter().flat_map(|find| &find.traversal.visited))
            .collect::<BTreeSet<_>>();
        let watches = output.watches.get_or_insert_default();
        watches.extend(
            paths
                .into_iter()
                .map(|path| QueryWatch::Directory { path: path.clone() }),
        );
        if !workspace_tree {
            browser::reconcile(input, &mut output);
        }
        let selection = if workspace_tree {
            output
                .selection
                .as_ref()
                .or_else(|| Some(input.view_selection()))
        } else {
            output.selection.as_ref()
        };
        let view_primary = selection.and_then(|selection| selection.primary.as_deref());
        let (preview_event, path) = match (event, primary) {
            (Event::Preview, Some(path)) => {
                let rows = &output.display.as_ref().unwrap().rows;
                if !(if workspace_tree {
                    model.entry(path).is_some()
                } else {
                    rows.iter().any(|row| row.id == path)
                }) {
                    bail!("Selected path is unavailable: {path}");
                }
                (event, Some(path))
            }
            (Event::Preview, None) => (Event::Unknown, view_primary),
            _ if workspace_tree => (
                event,
                view_primary.filter(|path| model.entry(path).is_some()),
            ),
            _ => (event, view_primary),
        };
        let query = path.map(|path| PreviewQuery {
            request: QueryRequest::Preview {
                path: path.into(),
                show_ignored: view.show_ignored,
            },
            path: path.into(),
        });
        if workspace_tree
            && (event == Event::FileDirectories
                || (input.mode == ModeId::FILTER && event != Event::Select))
        {
            view.browser
                .keep_surface(&self.services, preview_event, input, &mut output)?;
        } else {
            view.browser.update_surface(
                &self.services,
                preview_event,
                input,
                &mut output,
                query,
            )?;
        }
        view.yanks.advance(&self.services, event, &mut output);
        let listing_pending = view
            .directories
            .values()
            .any(|request| matches!(request, DirectoryRequest::Running(_)));
        if loading || listing_pending || view.git_status.loading() {
            output.requests.push(HostRequest::Schedule { after_ms: 50 });
        }
        Ok(output)
    }

    fn poll_operations(&mut self) -> Vec<PluginOutput> {
        let mut outputs = self
            .operation_completions
            .drain(..)
            .map(|completion| PluginOutput {
                completed_operations: vec![completion],
                ..PluginOutput::default()
            })
            .collect::<Vec<_>>();
        for view in self.views.values_mut() {
            outputs.extend(view.yanks.poll(&self.services));
        }
        outputs
    }

    fn remove_buffer_view(&mut self, buffer: BufferId, view: ViewId) {
        if let Some(mut view) = self.views.remove(&(buffer, view)) {
            self.operation_completions.extend(view.yanks.cancel());
        }
    }

    fn remove_view(&mut self, id: ViewId) {
        self.views.retain(|(_, view_id), view| {
            if *view_id == id {
                self.operation_completions.extend(view.yanks.cancel());
                false
            } else {
                true
            }
        });
    }
    fn remove_buffer(&mut self, id: BufferId) {
        self.models.remove(&id);
        self.views.retain(|(buffer, _), view| {
            if *buffer == id {
                self.operation_completions.extend(view.yanks.cancel());
                false
            } else {
                true
            }
        });
    }
}

fn open(output: &mut PluginOutput, path: &str, layer: bool) {
    output.requests.push(if layer {
        HostRequest::FileLayer {
            path: path.into(),
            line: 0,
        }
    } else {
        HostRequest::OpenBrowserSource {
            path: path.into(),
            line: 0,
        }
    });
}
