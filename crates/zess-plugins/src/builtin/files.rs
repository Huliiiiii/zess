use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    rc::Rc,
};
use zess_plugin::PathFilter;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use zess_plugin::{
    BufferId, FileEdit, FileTreeListing, HostRequest, ItemSelection, ModeId, OperationCompletion,
    PageDataSource, PluginInput, PluginOutput, QueryWatch, ViewId, WorkspaceFileEntry,
    WorkspaceFileTree, file_tree_parent,
};
use zess_ui::{ColumnAlignment, Display, DisplayRow};

use super::{
    Event, Services, ViewOptions,
    browser::{self, Browser, PreviewQuery, Task},
    file_actions::Yanks,
};
use zess_plugin::BufferPlugin;

use zess_services::{DirectoryEntry as Entry, DirectoryEntryKind, QueryRequest, QueryResult};

use zess_services::FileOperation as Operation;

mod events;
mod git_status;
mod operations;

use operations::RenameSession;

#[cfg(test)]
mod file_yank;

#[derive(Default)]
struct Model {
    pending: Rc<Vec<Operation>>,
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
    fn workspace_tree(&self, model: &Model, git_status: bool) -> WorkspaceFileTree {
        let directories = self
            .directories
            .keys()
            .map(|path| (path.clone(), self.directory_listing(path)))
            .collect();
        WorkspaceFileTree {
            expanded: self.expanded.clone(),
            show_ignored: self.show_ignored,
            directories,
            entries: self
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
                            .filter(|entry| self.show_ignored || !entry.ignored)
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
            badges: git_status.then(|| self.git_status.badges().clone()),
            git_scan: self.git_status.shared_scan(),
        }
    }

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

    fn display(
        &self,
        model: &Model,
        mode: ModeId,
        loading: bool,
        rows: Vec<DisplayRow>,
    ) -> Result<Display> {
        Ok(Display {
            column_alignment: ColumnAlignment::default(),
            right_inset: 1,
            rows_revision: None,
            tabs: Vec::new(),
            title: "Files".into(),
            loading,
            header: if self.filter.is_empty() || mode == ModeId::FILTER || self.find.is_some() {
                String::new()
            } else {
                format!("/{}", self.filter.source())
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
        })
    }

    fn update_preview(
        &mut self,
        services: &Services,
        model: &Model,
        event: Event,
        input: &PluginInput,
        output: &mut PluginOutput,
    ) -> Result<()> {
        let workspace_tree = self.find.is_none();
        let primary = input.selection.primary.as_deref();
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
                show_ignored: self.show_ignored,
            },
            path: path.into(),
        });
        if workspace_tree
            && (event == Event::FileDirectories
                || (input.mode == ModeId::FILTER && event != Event::Select))
        {
            self.browser
                .keep_surface(services, preview_event, input, output)?;
        } else {
            self.browser
                .update_surface(services, preview_event, input, output, query)?;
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

    fn rows(&self, git_status: &git_status::GitStatus) -> Vec<DisplayRow> {
        self.traversal
            .entries
            .iter()
            .filter(|entry| self.query.is_match(&entry.path))
            .map(|entry| {
                let mut row = DisplayRow {
                    id: entry.path.clone(),
                    text: entry.path.clone(),
                    ..DisplayRow::default()
                };
                git_status.decorate(&mut row, false);
                row
            })
            .collect()
    }

    fn set_query(&mut self, query: PathFilter) {
        if self.query.scope().unwrap_or("") != query.scope().unwrap_or("") {
            self.restart();
        }
        self.query = query;
    }

    fn restart(&mut self) {
        self.traversal = FindTraversal::new();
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
    pub(super) fn pending(&self, buffer: BufferId) -> Option<Rc<Vec<Operation>>> {
        Some(Rc::clone(&self.models.get(&buffer)?.pending))
    }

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
    fn page_data_source(&self) -> PageDataSource {
        PageDataSource::WorkspaceFiles
    }

    fn rebuilds_page_projection(&self) -> bool {
        true
    }

    fn validate_view_options(&self, options: &Value) -> Result<()> {
        FilesOptions::parse(options).map(|_| ())
    }

    fn update(
        &mut self,
        input: &PluginInput,
        _: &mut dyn zess_plugin::PluginHost,
    ) -> Result<PluginOutput> {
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
        view.handle_event(&self.services, model, event, input, &mut output)?;

        let find_changed = event == Event::Refresh
            || browser::changed(event, input, |watch| {
                matches!(watch, QueryWatch::Directory { .. })
            });
        if find_changed && let Some(find) = &mut view.find {
            find.restart();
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
            output.workspace_files = Some(view.workspace_tree(model, options.git_status));
        }
        let rows = if let Some(find) = &mut view.find {
            find.advance(&self.services, model, view.show_ignored, &mut output)?;
            find.rows(&view.git_status)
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
        output.display = Some(view.display(model, input.mode, loading, rows)?);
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
        view.update_preview(&self.services, model, event, input, &mut output)?;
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
